//! Snowflake key-pair JWT and bearer-token authentication.
//!
//! Secrets never leave this module except as an `Authorization` header value. Custom `Debug`
//! implementations redact the token and private key, and error messages never include key bytes.

use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use kestrel_core::{CoreError, CoreResult};
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use sha2::{Digest, Sha256};

const KEYPAIR_JWT: &str = "KEYPAIR_JWT";
const OAUTH: &str = "OAUTH";
const PROGRAMMATIC_ACCESS_TOKEN: &str = "PROGRAMMATIC_ACCESS_TOKEN";
const JWT_LIFETIME_SECONDS: u64 = 300;

/// Resolved Snowflake authentication.
pub enum SnowflakeAuth {
    /// Username plus an RSA private key; each request gets a fresh RS256 JWT.
    KeyPair(Arc<KeyPairAuth>),
    /// OAuth access token or programmatic access token.
    Token(Arc<TokenAuth>),
}

impl fmt::Debug for SnowflakeAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SnowflakeAuth(<redacted>)")
    }
}

impl SnowflakeAuth {
    /// Returns the bearer token and the `X-Snowflake-Authorization-Token-Type` header value.
    pub fn authorization(&self) -> CoreResult<(String, &'static str)> {
        match self {
            Self::KeyPair(key_pair) => Ok((key_pair.mint_jwt()?, KEYPAIR_JWT)),
            Self::Token(token) => Ok((token.token.clone(), token.token_type)),
        }
    }
}

/// Key-pair authentication material. The private key is never formatted.
pub struct KeyPairAuth {
    username: String,
    account: String,
    key_pair: RsaKeyPair,
    fingerprint: String,
}

impl fmt::Debug for KeyPairAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyPairAuth")
            .field("username", &self.username)
            .field("account", &self.account)
            .field("fingerprint", &self.fingerprint)
            .field("key_pair", &"<redacted>")
            .finish()
    }
}

impl KeyPairAuth {
    /// Parses an unencrypted PKCS#8 or PKCS#1 RSA PEM and computes Snowflake's public-key
    /// fingerprint (SHA-256 of the SubjectPublicKeyInfo DER, standard base64).
    pub fn from_pem(username: &str, account: &str, pem: &str) -> CoreResult<Self> {
        let (kind, der) = parse_pem(pem)?;
        let key_pair = match kind {
            PemKind::Pkcs8 => RsaKeyPair::from_pkcs8(&der),
            PemKind::Pkcs1 => RsaKeyPair::from_der(&der),
        }
        .map_err(|_| {
            CoreError::InvalidProfile(
                "invalid RSA private key; provide an unencrypted PKCS#8 or PKCS#1 PEM key"
                    .to_string(),
            )
        })?;

        let spki = spki_from_pkcs1_public(key_pair.public().as_ref());
        let digest = Sha256::digest(&spki);
        let fingerprint = base64_encode(&digest, false, true);

        Ok(Self {
            username: username.to_string(),
            account: account.to_string(),
            key_pair,
            fingerprint,
        })
    }

    /// Builds and signs a fresh JWT for the current time.
    pub fn mint_jwt(&self) -> CoreResult<String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| CoreError::Internal("system clock is before the Unix epoch".to_string()))?
            .as_secs();
        self.mint_jwt_at(now)
    }

    fn mint_jwt_at(&self, issued_at: u64) -> CoreResult<String> {
        let header = serde_json::json!({ "alg": "RS256", "typ": "JWT" });
        let claims = serde_json::json!({
            "iss": format!("{}.{}.{}", self.account, self.username, self.fingerprint),
            "sub": format!("{}.{}", self.account, self.username),
            "iat": issued_at,
            "exp": issued_at.saturating_add(JWT_LIFETIME_SECONDS),
        });
        let header = base64_encode(
            &serde_json::to_vec(&header).map_err(|err| CoreError::Internal(err.to_string()))?,
            true,
            false,
        );
        let claims = base64_encode(
            &serde_json::to_vec(&claims).map_err(|err| CoreError::Internal(err.to_string()))?,
            true,
            false,
        );
        let signing_input = format!("{header}.{claims}");
        let mut signature = vec![0u8; self.key_pair.public().modulus_len()];
        let rng = SystemRandom::new();
        self.key_pair
            .sign(
                &RSA_PKCS1_SHA256,
                &rng,
                signing_input.as_bytes(),
                &mut signature,
            )
            .map_err(|_| CoreError::Internal("failed to sign the Snowflake JWT".to_string()))?;
        Ok(format!(
            "{signing_input}.{}",
            base64_encode(&signature, true, false)
        ))
    }
}

/// Bearer-token authentication (OAuth access token or programmatic access token).
pub struct TokenAuth {
    token: String,
    token_type: &'static str,
}

impl fmt::Debug for TokenAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenAuth")
            .field("token", &"<redacted>")
            .field("token_type", &self.token_type)
            .finish()
    }
}

impl TokenAuth {
    /// Wraps a stored token. JWT-shaped tokens are treated as OAuth access tokens; Snowflake
    /// programmatic access tokens are opaque and use `PROGRAMMATIC_ACCESS_TOKEN`.
    pub fn new(token: String) -> Self {
        let token_type = if is_jwt_shaped(&token) {
            OAUTH
        } else {
            PROGRAMMATIC_ACCESS_TOKEN
        };
        Self { token, token_type }
    }

    /// The token type header value.
    pub fn token_type(&self) -> &'static str {
        self.token_type
    }
}

fn is_jwt_shaped(token: &str) -> bool {
    let mut parts = token.split('.');
    let (Some(header), Some(_payload), Some(_signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if header.is_empty() {
        return false;
    }
    let Some(bytes) = base64_decode(header, true) else {
        return false;
    };
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .is_some_and(|value| value.get("alg").and_then(|alg| alg.as_str()).is_some())
}

enum PemKind {
    Pkcs8,
    Pkcs1,
}

fn parse_pem(pem: &str) -> CoreResult<(PemKind, Vec<u8>)> {
    let text = pem.trim();
    let Some(begin) = text.find("-----BEGIN ") else {
        return Err(CoreError::InvalidProfile(
            "private key must be a PEM-encoded RSA key".to_string(),
        ));
    };
    let label_start = begin + "-----BEGIN ".len();
    let Some(label_end_offset) = text[label_start..].find("-----") else {
        return Err(CoreError::InvalidProfile(
            "malformed PEM private key".to_string(),
        ));
    };
    let label_end = label_start + label_end_offset;
    let label = &text[label_start..label_end];
    let footer = format!("-----END {label}-----");
    let Some(body_start_offset) = text[label_end + 5..].find('\n') else {
        return Err(CoreError::InvalidProfile(
            "malformed PEM private key".to_string(),
        ));
    };
    let body_start = label_end + 5 + body_start_offset + 1;
    let Some(body_end_offset) = text[body_start..].find(&footer) else {
        return Err(CoreError::InvalidProfile(
            "malformed PEM private key".to_string(),
        ));
    };
    let body = &text[body_start..body_start + body_end_offset];
    let kind = match label {
        "PRIVATE KEY" => PemKind::Pkcs8,
        "RSA PRIVATE KEY" => PemKind::Pkcs1,
        "ENCRYPTED PRIVATE KEY" => {
            return Err(CoreError::InvalidProfile(
                "encrypted private keys are not supported; decrypt the key before saving it"
                    .to_string(),
            ));
        }
        "OPENSSH PRIVATE KEY" => {
            return Err(CoreError::InvalidProfile(
                "OpenSSH private keys are not supported; use a PKCS#8 or PKCS#1 PEM RSA key"
                    .to_string(),
            ));
        }
        _ => {
            return Err(CoreError::InvalidProfile(
                "unsupported private key PEM type".to_string(),
            ));
        }
    };
    let der = base64_decode(body, false).ok_or_else(|| {
        CoreError::InvalidProfile("private key PEM contains invalid base64".to_string())
    })?;
    Ok((kind, der))
}

/// Wraps a PKCS#1 `RSAPublicKey` DER in a SubjectPublicKeyInfo structure.
fn spki_from_pkcs1_public(pkcs1: &[u8]) -> Vec<u8> {
    // SEQUENCE { SEQUENCE { OID rsaEncryption, NULL }, BIT STRING { 0, RSAPublicKey } }
    const RSA_ALGORITHM: &[u8] = &[
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let mut bit_string = Vec::with_capacity(pkcs1.len() + 1);
    bit_string.push(0);
    bit_string.extend_from_slice(pkcs1);
    let mut body = Vec::with_capacity(RSA_ALGORITHM.len() + bit_string.len() + 8);
    body.extend_from_slice(RSA_ALGORITHM);
    body.extend_from_slice(&der_element(0x03, &bit_string));
    der_element(0x30, &body)
}

fn der_element(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 5);
    out.push(tag);
    encode_der_length(body.len(), &mut out);
    out.extend_from_slice(body);
    out
}

fn encode_der_length(length: usize, out: &mut Vec<u8>) {
    if length < 0x80 {
        out.push(length as u8);
        return;
    }
    let bytes: Vec<u8> = length.to_be_bytes().into_iter().collect();
    let first = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len() - 1);
    let significant = &bytes[first..];
    out.push(0x80 | significant.len() as u8);
    out.extend_from_slice(significant);
}

fn base64_encode(bytes: &[u8], url_safe: bool, pad: bool) -> String {
    const STANDARD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let alphabet = if url_safe { URL } else { STANDARD };
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = *chunk.get(1).unwrap_or(&0);
        let third = *chunk.get(2).unwrap_or(&0);
        out.push(alphabet[(first >> 2) as usize] as char);
        out.push(alphabet[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(alphabet[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(alphabet[(third & 0x3f) as usize] as char);
        }
        if pad && chunk.len() < 3 {
            out.push('=');
            if chunk.len() == 1 {
                out.push('=');
            }
        }
    }
    out
}

fn base64_decode(input: &str, url_safe: bool) -> Option<Vec<u8>> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    let mut out = Vec::with_capacity(bytes.len().saturating_mul(3) / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    let mut padding = 0usize;
    for byte in bytes {
        if byte == b'=' {
            padding += 1;
            if padding > 2 {
                return None;
            }
            continue;
        }
        if padding > 0 {
            return None;
        }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' if !url_safe => 62,
            b'/' if !url_safe => 63,
            b'-' if url_safe => 62,
            b'_' if url_safe => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if bits >= 6 {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrips_standard_and_url_safe() {
        assert_eq!(base64_encode(b"Man", false, true), "TWFu");
        assert_eq!(base64_encode(b"M", false, true), "TQ==");
        assert_eq!(base64_encode(&[0xfb, 0xff], true, false), "-_8");
        assert_eq!(base64_decode("TWFu", false).unwrap(), b"Man");
        assert_eq!(base64_decode("TQ==", false).unwrap(), b"M");
        assert_eq!(base64_decode("-_8", true).unwrap(), vec![0xfb, 0xff]);
        assert!(base64_decode("***", false).is_none());
    }

    #[test]
    fn token_type_is_classified_without_exposing_the_token() {
        let header = base64_encode(br#"{"alg":"RS256","typ":"JWT"}"#, true, false);
        let oauth = TokenAuth::new(format!("{header}.payload.signature"));
        assert_eq!(oauth.token_type(), OAUTH);
        assert!(!format!("{oauth:?}").contains("payload"));
        let pat = TokenAuth::new("ver:1-hint:example-token".to_string());
        assert_eq!(pat.token_type(), PROGRAMMATIC_ACCESS_TOKEN);
    }

    const TEST_PKCS8_DER_B64: &str = "MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDMxQh5eW0BkCrzO2SfftW+TX7RJK+Z/Pe93S3BtCSWM/hNV4duOeINwMDZaE/qiZod0MfT3WKZLYcdkDwE6T0KFwJbkcWRKSY9D9v0ai85jgsBIxSyZgAwx/SIwQq/GJ6V6Wb4k7S2btXxK8FQRhknN8bHlIN+wackABIiE8T8nXkI2psNRpuffBHv7ceckHW87cZkouV61zD4e7reYy1UapA2fBpi71EzcvJILQZh/ZZ8j6NxoaBnixTSWS5RXOM4QMSkyUlvz2bKT0C4UTQR9KIKpfVITwdQVHRs0M41RWy/Je0wqaWGJGKm5urI3S4sP7QNO1CdktQnyREYhTilAgMBAAECggEAB4573hO7kJOz6g72iyZAmAm/FNPAQTQDJngLkLrnoL1hO+Vvg4NSUsSauUsuq86RJ+mE/k4Mre9urYodlObQkFdCCIQMIOu+VAGKUe47OOoDgPK8+EpoVmSCoytQjLXJYGnhGWpGAHd9oK1HMIGtuvNFfCcAZUSbOOphwO0u102deflB3i9/QERLxfP+0Ku5h1Pv3mcfGSdhAtMwn8ArOY3qOHdvp3CDWL/rjkJ67Ck3C3CiJhN4k1ws4IIiB/Y7aphV4QXbwGfzuEJo6WDTI4EFv7RQSqo6RFvdR5gf0xvrLlnMB/JRciFvzbOP/eI1xLE0iEcWuRhlVXpzG9F/LwKBgQDsmcHqP9sTHd69hSbRYGIPchuFmwvghEdR+GLLrLt7dkD1+tmUo0W8PJfvaDqPVWVF6slccgSmJmJZ1Fn/ojfW1N0milGA1eUH1xPaV01FHvKaPSVkOYgU4G3UxkwHuQiSjlXXG1oglVc+bYPZFjIoX95c0JbZ+85KiWxbA6BKkwKBgQDdjyT8cFav9fCGMYlUDd4JqtTg51XDJdOmqox5z9FnD4bvCCzAMQLIpQEw5pynWujzgp5305ENpKHZ/Kww8y3LQWJnLo3uJna3NQ62ejxZnKtq9fvG/a4h2V4CM65HBC1eDVrsCOOdqYX2vyTBanTdKXqP+YUvN1J9q7jl5dUa5wKBgA1apFJHZmMO1YqW4FkC+qXqh9kjpij27luXDGR4jGBsjUAU94DnMkFsnhq6JEwAwuWOWe0o1lBWbEirrqS6EDLE8vKA7ha6e+HUZt90+/yBwamo99pPUPn0rN5MjvAEppI3DGtGtPCP3Uu9vKpdEVmsB43vjAQjrUIRvZbpfnuXAoGAIZHw3rb+y4aOPScAUdYQEJLr0m/61KjEmvo4crSEXANERK+OaEiEzXYC6i/nCIyDw3HFJQ7PaavKQkdAp+IQzD1J9axeIPl+/19wrUF0J3fPmVNQJOSHH+XZkqfV/jipzxhi8GSgaGEpRSvNG+lPb7s7MNlzzqWpQBVm3J6oXX0CgYACYCqtKXnLsIyIiA20J4Ouj8FPXWfjPMt0kyGwm2Rwsof1yf96NUar8yf14HGsh+otFuiYsGPd7ponsuVJ1jA6BbasQE3XG8uWGmiGNQ5+aSO1u7xl6Gr4G+vI7IL3K6MbvUNiLNMcfri96/SEfae2Kpl/NqKnUOiAz8F0jFZx0g==";

    fn test_key_auth() -> KeyPairAuth {
        let pem =
            format!("-----BEGIN PRIVATE KEY-----\n{TEST_PKCS8_DER_B64}\n-----END PRIVATE KEY-----");
        KeyPairAuth::from_pem("KESTREL", "myorg-myaccount", &pem).unwrap()
    }

    #[test]
    fn key_pair_fingerprint_and_signed_jwt_are_well_formed() {
        let auth = test_key_auth();
        assert_eq!(
            auth.fingerprint,
            "vuKTXjVDs4beh/P0SZZ/454lrz+SugjC8S+aUYjfMZY="
        );
        let jwt = auth.mint_jwt_at(1_700_000_000).unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: serde_json::Value =
            serde_json::from_slice(&base64_decode(parts[0], true).unwrap()).unwrap();
        assert_eq!(header["alg"], "RS256");
        let claims: serde_json::Value =
            serde_json::from_slice(&base64_decode(parts[1], true).unwrap()).unwrap();
        assert_eq!(
            claims["iss"],
            "myorg-myaccount.KESTREL.vuKTXjVDs4beh/P0SZZ/454lrz+SugjC8S+aUYjfMZY="
        );
        assert_eq!(claims["sub"], "myorg-myaccount.KESTREL");
        assert_eq!(claims["exp"].as_u64(), Some(1_700_000_300));
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let signature = base64_decode(parts[2], true).unwrap();
        let public = auth.key_pair.public().as_ref();
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::RSA_PKCS1_2048_8192_SHA256,
            public,
        )
        .verify(signing_input.as_bytes(), &signature)
        .unwrap();
    }

    #[test]
    fn encrypted_pem_is_rejected() {
        let err = parse_pem(
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
        )
        .err()
        .unwrap();
        assert!(err.to_string().contains("encrypted"));
    }

    #[test]
    fn spki_wraps_pkcs1_with_der_lengths() {
        let spki = spki_from_pkcs1_public(&[0x30, 0x03, 0x02, 0x01, 0x01]);
        assert_eq!(spki[0], 0x30);
        assert_eq!(
            &spki[2..17],
            &[
                0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
                0x00,
            ]
        );
    }
}
