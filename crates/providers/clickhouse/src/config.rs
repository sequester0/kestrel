//! Profile to ClickHouse HTTP endpoint configuration.

use std::fmt;

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind, TlsMode,
};
use kestrel_provider_http::{CONNECT_TIMEOUT, HttpAuth, USER_AGENT, map_reqwest_error, reqwest};

/// Default ClickHouse HTTP port.
pub const DEFAULT_HTTP_PORT: u16 = 8123;
/// Default ClickHouse HTTPS port.
pub const DEFAULT_HTTPS_PORT: u16 = 8443;
/// Default database name used when the profile does not configure one.
pub const DEFAULT_DATABASE: &str = "default";

/// Resolved ClickHouse HTTP endpoint and credentials.
#[derive(Clone)]
pub struct ClickHouseConfig {
    /// `http(s)://host[:port][/base/path]` without a trailing slash.
    pub base_url: String,
    /// Value for the `Host` header.
    pub host_header: String,
    /// Basic authentication credentials.
    pub auth: Option<HttpAuth>,
    /// Default database.
    pub database: String,
    /// Selected URL scheme (`http` or `https`).
    pub scheme: String,
    /// TLS policy selected by the profile.
    pub tls: TlsMode,
    /// Whether certificate verification is intentionally disabled.
    pub danger_accept_invalid_certs: bool,
}

impl fmt::Debug for ClickHouseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClickHouseConfig")
            .field("base_url", &self.base_url)
            .field("host_header", &self.host_header)
            .field("auth", &self.auth)
            .field("database", &self.database)
            .field("scheme", &self.scheme)
            .field("tls", &self.tls)
            .field(
                "danger_accept_invalid_certs",
                &self.danger_accept_invalid_certs,
            )
            .finish()
    }
}

impl ClickHouseConfig {
    /// Resolves the endpoint, credentials and TLS policy for `profile`.
    pub fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
    ) -> CoreResult<Self> {
        if profile.kind != ServiceKind::ClickHouse {
            return Err(CoreError::InvalidProfile(format!(
                "expected a ClickHouse profile, got {}",
                profile.kind.label()
            )));
        }

        let (username, secret_key) = match &profile.auth {
            AuthMethod::Credentials {
                username,
                secret_key,
            } => (username, secret_key),
            _ => {
                return Err(CoreError::InvalidProfile(
                    "ClickHouse requires username and password authentication".to_string(),
                ));
            }
        };
        if username.trim().is_empty() && !profile.kind.allows_empty_username() {
            return Err(CoreError::InvalidProfile(
                "username must not be empty".to_string(),
            ));
        }

        // ClickHouse's default local user commonly has no password, so a missing keyring entry
        // means an empty password for this service kind.
        let password = secrets.get(secret_key)?.unwrap_or_default();
        let auth = Some(HttpAuth::new(username.clone(), password));

        let raw = profile.host.trim();
        if raw.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }
        if raw.contains('?') || raw.contains('#') {
            return Err(CoreError::InvalidProfile(
                "host must not contain a query string or fragment".to_string(),
            ));
        }

        let (explicit_scheme, remainder) = if raw
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        {
            (Some("https"), &raw[8..])
        } else if raw
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        {
            (Some("http"), &raw[7..])
        } else if let Some((scheme, _)) = raw.split_once("://") {
            return Err(CoreError::InvalidProfile(format!(
                "unsupported URL scheme `{scheme}`; use http:// or https://"
            )));
        } else {
            (None, raw)
        };

        let (authority, base_path) = match remainder.split_once('/') {
            Some((authority, path)) => (authority, format!("/{}", path.trim_end_matches('/'))),
            None => (remainder, String::new()),
        };
        if authority.contains('@') {
            return Err(CoreError::InvalidProfile(
                "host must not embed credentials; use the username and password fields".to_string(),
            ));
        }

        let (host, explicit_port) = split_host_port(authority);
        let host = host.trim();
        if host.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must include a host name".to_string(),
            ));
        }
        if explicit_port == Some(0) || profile.port == Some(0) {
            return Err(CoreError::InvalidProfile(
                "port must be greater than zero".to_string(),
            ));
        }

        let requires_https = matches!(profile.tls, TlsMode::Require | TlsMode::VerifyFull);
        let scheme = match explicit_scheme {
            Some("http") if requires_https => {
                return Err(CoreError::InvalidProfile(
                    "TLS mode requires HTTPS; use an https:// host or change the TLS mode"
                        .to_string(),
                ));
            }
            Some("https") if profile.tls == TlsMode::Disable => {
                return Err(CoreError::InvalidProfile(
                    "TLS is disabled but the host uses https://".to_string(),
                ));
            }
            Some(scheme) => scheme,
            None if requires_https => "https",
            None => "http",
        };

        let port = match explicit_port {
            Some(port) => port,
            None => match profile.port {
                // Profiles created by the UI always carry the default HTTP port; HTTPS uses
                // ClickHouse's 8443 unless the user writes an explicit host port.
                Some(DEFAULT_HTTP_PORT) if scheme == "https" => DEFAULT_HTTPS_PORT,
                Some(port) => port,
                None if scheme == "https" => DEFAULT_HTTPS_PORT,
                None => DEFAULT_HTTP_PORT,
            },
        };

        let authority_for_url = if Some(port) == default_scheme_port(scheme) {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        let host_header = authority_for_url.clone();
        let base_url = format!("{scheme}://{authority_for_url}{base_path}");
        let database = profile
            .database
            .as_deref()
            .map(str::trim)
            .filter(|database| !database.is_empty())
            .unwrap_or(DEFAULT_DATABASE)
            .to_string();

        Ok(Self {
            base_url,
            host_header,
            auth,
            database,
            scheme: scheme.to_string(),
            tls: profile.tls,
            danger_accept_invalid_certs: profile.tls == TlsMode::Require,
        })
    }

    /// Builds the HTTP client used for ClickHouse requests.
    ///
    /// The client reuses the shared rustls + ring stack from `kestrel-provider-http` via its
    /// re-exported `reqwest` and never follows redirects (which could leak Basic credentials).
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

fn split_host_port(authority: &str) -> (&str, Option<u16>) {
    if let Some(offset) = authority.strip_prefix('[').and_then(|rest| rest.find(']')) {
        let closing = offset + 1;
        let host = &authority[..=closing];
        let port = authority[closing + 1..]
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok());
        return (host, port);
    }

    match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            match port.parse::<u16>() {
                Ok(port) => (host, Some(port)),
                Err(_) => (authority, None),
            }
        }
        _ => (authority, None),
    }
}

fn default_scheme_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use kestrel_core::{Environment, InMemorySecretStore, SecretKey};
    use uuid::Uuid;

    use super::*;

    fn clickhouse_profile(host: &str) -> ConnectionProfile {
        let id = Uuid::new_v4();
        ConnectionProfile::new(
            "analytics",
            ServiceKind::ClickHouse,
            Environment::Dev,
            host,
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(id),
            },
        )
    }

    fn with_password(profile: &ConnectionProfile, password: Option<&str>) -> InMemorySecretStore {
        let store = InMemorySecretStore::new();
        if let Some(password) = password
            && let Some(key) = profile.auth.secret_key()
        {
            store.set(key, password).unwrap();
        }
        store
    }

    #[test]
    fn defaults_to_http_port_8123_and_default_database() {
        let profile = clickhouse_profile("clickhouse.internal");
        let secrets = with_password(&profile, Some("secret"));
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();

        assert_eq!(config.base_url, "http://clickhouse.internal:8123");
        assert_eq!(config.host_header, "clickhouse.internal:8123");
        assert_eq!(config.database, "default");
        assert_eq!(config.scheme, "http");
        assert!(!config.danger_accept_invalid_certs);
        assert_eq!(config.auth.as_ref().unwrap().username, "kestrel");
        assert_eq!(config.auth.as_ref().unwrap().password, "secret");
    }

    #[test]
    fn tls_modes_select_https_and_8443() {
        let mut profile = clickhouse_profile("clickhouse.internal");
        let secrets = with_password(&profile, Some("secret"));

        profile.tls = TlsMode::Require;
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(config.base_url, "https://clickhouse.internal:8443");
        assert!(config.danger_accept_invalid_certs);

        profile.tls = TlsMode::VerifyFull;
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(config.base_url, "https://clickhouse.internal:8443");
        assert!(!config.danger_accept_invalid_certs);

        profile.tls = TlsMode::Prefer;
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(config.base_url, "http://clickhouse.internal:8123");
    }

    #[test]
    fn explicit_scheme_and_port_rules() {
        let mut profile = clickhouse_profile("https://clickhouse.internal");
        let secrets = with_password(&profile, Some("secret"));
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(config.base_url, "https://clickhouse.internal:8443");

        profile.host = "https://clickhouse.internal:8123".to_string();
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(config.base_url, "https://clickhouse.internal:8123");

        profile.host = "https://clickhouse.internal/clickhouse".to_string();
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(
            config.base_url,
            "https://clickhouse.internal:8443/clickhouse"
        );

        profile.tls = TlsMode::Disable;
        let error = ClickHouseConfig::from_profile(&profile, &secrets).unwrap_err();
        assert!(matches!(error, CoreError::InvalidProfile(_)));

        profile.host = "http://clickhouse.internal".to_string();
        profile.tls = TlsMode::Require;
        let error = ClickHouseConfig::from_profile(&profile, &secrets).unwrap_err();
        assert!(matches!(error, CoreError::InvalidProfile(_)));

        profile.host = "clickhouse.internal".to_string();
        profile.port = Some(18123);
        profile.tls = TlsMode::Prefer;
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        assert_eq!(config.base_url, "http://clickhouse.internal:18123");
    }

    #[test]
    fn supports_ipv6_database_and_empty_password() {
        let mut profile = clickhouse_profile("[::1]");
        profile.database = Some(" analytics ".to_string());
        let secrets = with_password(&profile, None);
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();

        assert_eq!(config.base_url, "http://[::1]:8123");
        assert_eq!(config.database, "analytics");
        assert_eq!(config.auth.as_ref().unwrap().password, "");
    }

    #[test]
    fn debug_redacts_password() {
        let profile = clickhouse_profile("clickhouse.internal");
        let secrets = with_password(&profile, Some("super-secret"));
        let config = ClickHouseConfig::from_profile(&profile, &secrets).unwrap();
        let debug = format!("{config:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("super-secret"));
    }

    #[test]
    fn rejects_invalid_profiles() {
        let mut profile = clickhouse_profile("clickhouse.internal");
        let secrets = with_password(&profile, Some("secret"));

        profile.kind = ServiceKind::Postgres;
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());

        let mut profile = clickhouse_profile("user:pass@clickhouse.internal");
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());

        profile.host = "clickhouse.internal:0".to_string();
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());

        profile.host = "ftp://clickhouse.internal".to_string();
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());

        profile.host = "clickhouse.internal?password=leak".to_string();
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());

        profile.host = "clickhouse.internal#fragment".to_string();
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());

        profile.host = "   ".to_string();
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());

        let mut profile = clickhouse_profile("clickhouse.internal");
        profile.auth = AuthMethod::WindowsAuth;
        assert!(ClickHouseConfig::from_profile(&profile, &secrets).is_err());
    }
}
