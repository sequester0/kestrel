//! Profile to Snowflake SQL REST API configuration.

use std::fmt;
use std::sync::Arc;

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind, TlsMode,
};
use kestrel_provider_http::{CONNECT_TIMEOUT, USER_AGENT, map_reqwest_error, reqwest};

use crate::auth::{KeyPairAuth, SnowflakeAuth, TokenAuth};

/// Default Snowflake SQL API port.
pub const DEFAULT_PORT: u16 = 443;
/// Domain suffix of Snowflake account hosts.
pub const SNOWFLAKE_DOMAIN: &str = ".snowflakecomputing.com";

/// Resolved Snowflake endpoint and authentication.
#[derive(Clone)]
pub struct SnowflakeConfig {
    /// `https://host[:port]` without a trailing slash.
    pub base_url: String,
    /// Value for the `Host` header.
    pub host_header: String,
    /// Account identifier used in key-pair JWT claims.
    pub account: String,
    /// Optional active database.
    pub database: Option<String>,
    /// Resolved authentication. Custom `Debug` redacts it.
    pub auth: Arc<SnowflakeAuth>,
    /// Whether certificate verification is intentionally disabled.
    pub danger_accept_invalid_certs: bool,
}

impl fmt::Debug for SnowflakeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnowflakeConfig")
            .field("base_url", &self.base_url)
            .field("host_header", &self.host_header)
            .field("account", &self.account)
            .field("database", &self.database)
            .field("auth", &"<redacted>")
            .field(
                "danger_accept_invalid_certs",
                &self.danger_accept_invalid_certs,
            )
            .finish()
    }
}

impl SnowflakeConfig {
    /// Resolves the endpoint, TLS policy and authentication for `profile`.
    pub fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
    ) -> CoreResult<Self> {
        if profile.kind != ServiceKind::Snowflake {
            return Err(CoreError::InvalidProfile(format!(
                "expected a Snowflake profile, got {}",
                profile.kind.label()
            )));
        }

        let (host, port) = normalize_host(&profile.host, profile.port)?;
        let (host_name, host_port) = split_host_port(&host)?;
        let host_name = host_name.to_ascii_lowercase();
        let port = host_port.unwrap_or(port);
        if port == 0 {
            return Err(CoreError::InvalidProfile(
                "port must be greater than zero".to_string(),
            ));
        }
        let Some(account) = host_name.strip_suffix(SNOWFLAKE_DOMAIN) else {
            return Err(CoreError::InvalidProfile(format!(
                "Snowflake host must end with `{SNOWFLAKE_DOMAIN}`"
            )));
        };
        if account.is_empty() || account.ends_with('.') {
            return Err(CoreError::InvalidProfile(
                "Snowflake host must include an account identifier".to_string(),
            ));
        }

        let host_header = if port == DEFAULT_PORT {
            host_name.clone()
        } else {
            format!("{host_name}:{port}")
        };
        let base_url = format!("https://{host_header}");

        if profile.tls == TlsMode::Disable {
            return Err(CoreError::InvalidProfile(
                "Snowflake connections require TLS".to_string(),
            ));
        }
        let danger_accept_invalid_certs = profile.tls == TlsMode::Require;

        let auth = match &profile.auth {
            AuthMethod::Credentials {
                username,
                secret_key,
            } => {
                if username.trim().is_empty() {
                    return Err(CoreError::InvalidProfile(
                        "username must not be empty".to_string(),
                    ));
                }
                let pem = secrets
                    .get(secret_key)?
                    .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
                let key_pair = KeyPairAuth::from_pem(username.trim(), account, &pem)?;
                Arc::new(SnowflakeAuth::KeyPair(Arc::new(key_pair)))
            }
            AuthMethod::ApiToken { secret_key, .. } => {
                let token = secrets
                    .get(secret_key)?
                    .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
                let token = token.trim();
                if token.is_empty() {
                    return Err(CoreError::InvalidProfile(
                        "token must not be empty".to_string(),
                    ));
                }
                Arc::new(SnowflakeAuth::Token(Arc::new(TokenAuth::new(
                    token.to_string(),
                ))))
            }
            _ => {
                return Err(CoreError::InvalidProfile(
                    "Snowflake requires a private key or an access token".to_string(),
                ));
            }
        };

        let database = profile
            .database
            .as_deref()
            .map(str::trim)
            .filter(|database| !database.is_empty())
            .map(str::to_string);

        Ok(Self {
            base_url,
            host_header,
            account: account.to_string(),
            database,
            auth,
            danger_accept_invalid_certs,
        })
    }

    /// Builds the HTTP client used for Snowflake requests.
    ///
    /// The client uses the shared rustls + ring stack via the re-exported `reqwest` and never
    /// follows redirects, which could leak the bearer token to another host.
    pub fn build_client(&self) -> CoreResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none());
        if self.danger_accept_invalid_certs {
            builder = builder.danger_accept_invalid_certs(true);
        }
        builder.build().map_err(map_reqwest_error)
    }
}

fn normalize_host(raw: &str, default_port: Option<u16>) -> CoreResult<(String, u16)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(CoreError::InvalidProfile(
            "host must not be empty".to_string(),
        ));
    }
    if raw.contains(['@', '?', '#']) {
        return Err(CoreError::InvalidProfile(
            "Snowflake hosts must not contain `@`, `?` or `#`".to_string(),
        ));
    }
    let (without_scheme, had_scheme) = if let Some(rest) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("HTTPS://"))
    {
        (rest, true)
    } else if raw.contains("://") {
        return Err(CoreError::InvalidProfile(
            "Snowflake connections require HTTPS".to_string(),
        ));
    } else {
        (raw, false)
    };
    let without_scheme = without_scheme.trim_end_matches('/');
    if without_scheme.is_empty() {
        return Err(CoreError::InvalidProfile(
            "host must include an account identifier".to_string(),
        ));
    }
    if without_scheme.contains('/') {
        return Err(CoreError::InvalidProfile(
            "Snowflake host must not include a path".to_string(),
        ));
    }
    let (host, explicit_port) = split_host_port(without_scheme)?;
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(CoreError::InvalidProfile(
            "host must include a valid host name".to_string(),
        ));
    }
    let has_domain = host.to_ascii_lowercase().ends_with(SNOWFLAKE_DOMAIN);
    if had_scheme && !has_domain {
        return Err(CoreError::InvalidProfile(format!(
            "Snowflake host must end with `{SNOWFLAKE_DOMAIN}`"
        )));
    }
    let host = if has_domain {
        host.to_string()
    } else {
        format!("{host}{SNOWFLAKE_DOMAIN}")
    };
    let port = explicit_port.unwrap_or_else(|| default_port.unwrap_or(DEFAULT_PORT));
    Ok((host, port))
}

fn split_host_port(authority: &str) -> CoreResult<(&str, Option<u16>)> {
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return Err(CoreError::InvalidProfile(
                "Snowflake host must not include an IPv6 address".to_string(),
            ));
        }
        if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(CoreError::InvalidProfile(
                "port must be a number".to_string(),
            ));
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| CoreError::InvalidProfile("port is out of range".to_string()))?;
        return Ok((host, Some(port)));
    }
    Ok((authority, None))
}

#[cfg(test)]
mod tests {
    use kestrel_core::{Environment, InMemorySecretStore, SecretKey};
    use uuid::Uuid;

    use super::*;

    fn profile(host: &str) -> ConnectionProfile {
        let id = Uuid::new_v4();
        ConnectionProfile::new(
            "warehouse",
            ServiceKind::Snowflake,
            Environment::Dev,
            host,
            AuthMethod::ApiToken {
                username: None,
                secret_key: SecretKey::for_profile(id),
            },
        )
    }

    fn config(host: &str) -> CoreResult<SnowflakeConfig> {
        let profile = profile(host);
        let secrets = InMemorySecretStore::new();
        secrets
            .set(
                profile.auth.secret_key().unwrap(),
                "ver:1-hint:example-token",
            )
            .unwrap();
        SnowflakeConfig::from_profile(&profile, &secrets)
    }

    #[test]
    fn bare_account_and_https_hosts_normalize_to_the_snowflake_domain() {
        let from_account = config("myorg-myaccount").unwrap();
        assert_eq!(
            from_account.base_url,
            "https://myorg-myaccount.snowflakecomputing.com"
        );
        assert_eq!(from_account.account, "myorg-myaccount");

        let from_host = config("https://xy12345.us-east-1.snowflakecomputing.com/").unwrap();
        assert_eq!(
            from_host.base_url,
            "https://xy12345.us-east-1.snowflakecomputing.com"
        );
        assert_eq!(from_host.account, "xy12345.us-east-1");
    }

    #[test]
    fn plaintext_hosts_paths_and_embedded_credentials_are_rejected() {
        assert!(config("http://myaccount.snowflakecomputing.com").is_err());
        assert!(config("myaccount@example.com").is_err());
        assert!(config("https://myaccount.snowflakecomputing.com/api").is_err());
        assert!(config("https://example.com").is_err());
    }

    #[test]
    fn tls_modes_require_https_and_require_can_disable_verification() {
        let mut profile = profile("myaccount");
        let secrets = InMemorySecretStore::new();
        secrets
            .set(
                profile.auth.secret_key().unwrap(),
                "ver:1-hint:example-token",
            )
            .unwrap();
        profile.tls = TlsMode::Disable;
        assert!(SnowflakeConfig::from_profile(&profile, &secrets).is_err());
        profile.tls = TlsMode::Require;
        let config = SnowflakeConfig::from_profile(&profile, &secrets).unwrap();
        assert!(config.danger_accept_invalid_certs);
    }

    #[test]
    fn debug_redacts_the_token() {
        let config = config("myaccount").unwrap();
        let text = format!("{config:?}");
        assert!(!text.contains("example-token"));
        assert!(text.contains("redacted"));
    }
}
