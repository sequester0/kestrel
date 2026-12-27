//! `SHA256SUMS.txt` parsing and constant-time digest verification.

use kestrel_core::{CoreError, CoreResult};
use sha2::{Digest, Sha256};

/// Maximum accepted size of a `SHA256SUMS.txt` response body.
pub const MAX_CHECKSUM_FILE_BYTES: usize = 64 * 1024;

/// Finalizes a SHA-256 hasher into a fixed 32-byte digest.
pub(crate) fn finalize_sha256(hasher: Sha256) -> [u8; 32] {
    let digest = hasher.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(digest.as_slice());
    output
}

/// Parses `SHA256SUMS.txt` and returns the unique digest for `expected_asset`.
///
/// Both text mode (`<hex>  <name>`) and binary mode (`<hex> *<name>`) lines are accepted. Every
/// non-empty line must be well-formed, and exactly one entry may match `expected_asset`.
pub fn parse_sha256sums(body: &str, expected_asset: &str) -> CoreResult<[u8; 32]> {
    if body.len() > MAX_CHECKSUM_FILE_BYTES {
        return Err(CoreError::Provider(format!(
            "{CHECKSUM_FILE_NAME} exceeds {MAX_CHECKSUM_FILE_BYTES} bytes"
        )));
    }

    let mut expected: Option<[u8; 32]> = None;
    for (index, raw_line) in body.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let (digest, name) = parse_checksum_line(line).ok_or_else(|| {
            CoreError::Provider(format!("malformed {CHECKSUM_FILE_NAME} line {}", index + 1))
        })?;
        if name == expected_asset {
            if expected.is_some() {
                return Err(CoreError::Provider(format!(
                    "duplicate SHA-256 entry for {expected_asset} in {CHECKSUM_FILE_NAME}"
                )));
            }
            expected = Some(digest);
        }
    }

    expected.ok_or_else(|| {
        CoreError::Provider(format!(
            "missing SHA-256 entry for {expected_asset} in {CHECKSUM_FILE_NAME}"
        ))
    })
}

/// Compares two digests without early exit.
pub(crate) fn verify_digest(actual: &[u8; 32], expected: &[u8; 32]) -> CoreResult<()> {
    let mut difference = 0u8;
    for (left, right) in actual.iter().zip(expected.iter()) {
        difference |= left ^ right;
    }
    if difference == 0 {
        Ok(())
    } else {
        Err(CoreError::Provider(
            "downloaded update failed SHA-256 checksum verification".to_string(),
        ))
    }
}

const CHECKSUM_FILE_NAME: &str = "SHA256SUMS.txt";

fn parse_checksum_line(line: &str) -> Option<([u8; 32], &str)> {
    let bytes = line.as_bytes();
    // 64 hex chars + "  " or " *" + at least one filename byte.
    if bytes.len() < 67 || bytes[64] != b' ' {
        return None;
    }
    if bytes[65] != b' ' && bytes[65] != b'*' {
        return None;
    }
    let digest = decode_hex_32(&bytes[..64])?;
    let name = std::str::from_utf8(&bytes[66..]).ok()?;
    if name.is_empty() {
        return None;
    }
    Some((digest, name))
}

fn decode_hex_32(hex: &[u8]) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut output = [0u8; 32];
    for (index, pair) in hex.as_chunks::<2>().0.iter().enumerate() {
        let high = hex_nibble(pair[0])?;
        let low = hex_nibble(pair[1])?;
        output[index] = (high << 4) | low;
    }
    Some(output)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELLO_DIGEST: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn digest_hex(data: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(data);
        finalize_sha256(hasher)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn parses_text_mode_entry_among_other_assets() {
        let body = format!(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  other-asset.zip\n\
             {HELLO_DIGEST}  kestrel-linux-x86_64.tar.gz\n"
        );
        let digest = parse_sha256sums(&body, "kestrel-linux-x86_64.tar.gz").unwrap();
        let mut expected = [0u8; 32];
        expected.copy_from_slice(&decode_hex_32(HELLO_DIGEST.as_bytes()).unwrap());
        assert_eq!(digest, expected);
        assert_eq!(digest_hex(b"hello"), HELLO_DIGEST);
    }

    #[test]
    fn parses_binary_mode_asterisk_entry_and_uppercase_hex() {
        let upper = HELLO_DIGEST.to_ascii_uppercase();
        let body = format!("{upper} *kestrel-windows-x86_64.exe\r\n");
        let digest = parse_sha256sums(&body, "kestrel-windows-x86_64.exe").unwrap();
        assert_eq!(digest_hex(b"hello"), HELLO_DIGEST);
        assert_eq!(digest, decode_hex_32(HELLO_DIGEST.as_bytes()).unwrap());
    }

    #[test]
    fn rejects_missing_entry_or_empty_body() {
        let body = format!("{HELLO_DIGEST}  kestrel-linux-x86_64.tar.gz\n");
        assert!(parse_sha256sums(&body, "kestrel-windows-x86_64.exe").is_err());
        assert!(parse_sha256sums("", "kestrel-windows-x86_64.exe").is_err());
    }

    #[test]
    fn rejects_duplicate_matching_entries() {
        let body = format!(
            "{HELLO_DIGEST}  kestrel-linux-x86_64.tar.gz\n\
             {HELLO_DIGEST}  kestrel-linux-x86_64.tar.gz\n"
        );
        assert!(parse_sha256sums(&body, "kestrel-linux-x86_64.tar.gz").is_err());
    }

    #[test]
    fn rejects_malformed_lines() {
        let malformed = [
            "not-hex  kestrel-linux-x86_64.tar.gz",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz  kestrel-linux-x86_64.tar.gz",
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824 kestrel-linux-x86_64.tar.gz",
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824  ",
        ];
        for body in malformed {
            assert!(
                parse_sha256sums(body, "kestrel-linux-x86_64.tar.gz").is_err(),
                "expected malformed body to be rejected: {body}"
            );
        }

        let bad_other_line =
            format!("short  other.zip\n{HELLO_DIGEST}  kestrel-linux-x86_64.tar.gz\n");
        assert!(parse_sha256sums(&bad_other_line, "kestrel-linux-x86_64.tar.gz").is_err());
    }

    #[test]
    fn verify_digest_accepts_equal_and_rejects_mismatch() {
        let expected = decode_hex_32(HELLO_DIGEST.as_bytes()).unwrap();
        assert!(verify_digest(&expected, &expected).is_ok());
        let mut wrong = expected;
        wrong[0] ^= 0x01;
        let err = verify_digest(&wrong, &expected).unwrap_err();
        assert!(err.to_string().contains("checksum"));
    }

    #[test]
    fn rejects_oversized_manifest() {
        let body = "x".repeat(MAX_CHECKSUM_FILE_BYTES + 1);
        assert!(parse_sha256sums(&body, "asset").is_err());
    }
}
