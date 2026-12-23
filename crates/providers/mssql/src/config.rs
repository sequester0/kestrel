//! Translation of a Kestrel [`ConnectionProfile`] into a `tiberius` configuration.
//!
//! Named instances (`host\INSTANCE`) are passed to tiberius' SQL Browser support: the host is
//! split, the instance name is set and tiberius resolves the dynamic port over SSRP (UDP 1434).

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind, TlsMode,
};
use tiberius::{AuthMethod as TiberiusAuth, Config, EncryptionLevel};

/// Default SQL Server port.
pub const DEFAULT_PORT: u16 = 1433;

/// Default SQL Browser port used for named instances.
pub const DEFAULT_BROWSER_PORT: u16 = 1434;

/// Splits `host\INSTANCE` into the network host and the optional instance name.
///
/// Whitespace around both parts is trimmed and an empty instance name is treated as absent.
pub fn split_host(host: &str) -> (String, Option<String>) {
    match host.split_once('\\') {
        Some((host, instance)) => {
            let instance = instance.trim();
            (
                host.trim().to_string(),
                (!instance.is_empty()).then(|| instance.to_string()),
            )
        }
        None => (host.trim().to_string(), None),
    }
}

/// Maps a profile TLS mode to tiberius' encryption level.
pub fn encryption_level(mode: TlsMode) -> EncryptionLevel {
    match mode {
        TlsMode::Disable => EncryptionLevel::NotSupported,
        TlsMode::Prefer => EncryptionLevel::On,
        TlsMode::Require | TlsMode::VerifyFull => EncryptionLevel::Required,
    }
}

/// Whether the server certificate should be accepted without validation.
///
/// `VerifyFull` is the only mode that validates the chain.
pub fn trust_server_certificate(mode: TlsMode) -> bool {
    matches!(mode, TlsMode::Prefer | TlsMode::Require)
}

/// Builds a `tiberius` configuration from a profile and its secret store.
///
/// Only MSSQL profiles are accepted. SQL authentication reads the password from `secrets`;
/// integrated (Windows) authentication is only available on Windows.
pub fn build_config(profile: &ConnectionProfile, secrets: &dyn SecretStore) -> CoreResult<Config> {
    if profile.kind != ServiceKind::Mssql {
        return Err(CoreError::InvalidProfile(format!(
            "the MSSQL provider cannot connect {} profiles",
            profile.kind.label()
        )));
    }

    let (host, instance) = split_host(&profile.host);
    if host.is_empty() {
        return Err(CoreError::InvalidProfile(
            "host must not be empty".to_string(),
        ));
    }

    let mut config = Config::new();
    config.host(&host);
    config.application_name("Kestrel");
    config.encryption(encryption_level(profile.tls));
    if trust_server_certificate(profile.tls) {
        config.trust_cert();
    }

    // A named instance resolves its dynamic port through the SQL Browser. The profile's default
    // port (1433) is not an explicit override in that case, so it must not replace the browser
    // lookup port (1434).
    let explicit_port = profile.port.filter(|port| *port != DEFAULT_PORT);
    match (instance.as_deref(), explicit_port) {
        // A named instance without an explicit port lets the SQL Browser resolve the port
        // (tiberius defaults its lookup port to 1434).
        (Some(instance), None) => config.instance_name(instance),
        (Some(instance), Some(port)) => {
            config.instance_name(instance);
            config.port(port);
        }
        (None, Some(port)) => config.port(port),
        (None, None) => config.port(profile.port.unwrap_or(DEFAULT_PORT)),
    };

    if let Some(database) = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|database| !database.is_empty())
    {
        config.database(database);
    }

    config.authentication(resolve_auth(profile, secrets)?);
    Ok(config)
}

/// Resolves the tiberius authentication method for a profile.
fn resolve_auth(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
) -> CoreResult<TiberiusAuth> {
    match &profile.auth {
        AuthMethod::Credentials {
            username,
            secret_key,
        } => {
            let password = secrets.get(secret_key)?.unwrap_or_default();
            Ok(TiberiusAuth::sql_server(username, password))
        }
        AuthMethod::WindowsAuth => windows_auth(),
        other => Err(CoreError::InvalidProfile(format!(
            "MSSQL does not support {} authentication",
            other.kind().label()
        ))),
    }
}

#[cfg(windows)]
fn windows_auth() -> CoreResult<TiberiusAuth> {
    Ok(TiberiusAuth::Integrated)
}

#[cfg(not(windows))]
fn windows_auth() -> CoreResult<TiberiusAuth> {
    Err(CoreError::Unsupported(
        "Windows Authentication is only supported on Windows",
    ))
}

#[cfg(test)]
mod tests {
    use kestrel_core::{Environment, InMemorySecretStore, SecretKey};
    use uuid::Uuid;

    use super::*;

    fn credentials(username: &str) -> AuthMethod {
        AuthMethod::Credentials {
            username: username.to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        }
    }

    fn profile(host: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            host,
            credentials("sa"),
        );
        profile.database = Some("app".to_string());
        profile
    }

    #[test]
    fn splits_named_instances() {
        assert_eq!(
            split_host("sql.internal\\SQLEXPRESS"),
            ("sql.internal".to_string(), Some("SQLEXPRESS".to_string()))
        );
        assert_eq!(
            split_host("  sql.internal \\ INSTANCE  "),
            ("sql.internal".to_string(), Some("INSTANCE".to_string()))
        );
        assert_eq!(
            split_host("sql.internal"),
            ("sql.internal".to_string(), None)
        );
        assert_eq!(
            split_host("sql.internal\\"),
            ("sql.internal".to_string(), None)
        );
        assert_eq!(
            split_host("sql.internal\\   "),
            ("sql.internal".to_string(), None)
        );
        assert_eq!(
            split_host("sql.internal\\A\\B"),
            ("sql.internal".to_string(), Some("A\\B".to_string()))
        );
    }

    #[test]
    fn maps_tls_modes_to_encryption_and_trust() {
        assert_eq!(
            encryption_level(TlsMode::Disable),
            EncryptionLevel::NotSupported
        );
        assert_eq!(encryption_level(TlsMode::Prefer), EncryptionLevel::On);
        assert_eq!(
            encryption_level(TlsMode::Require),
            EncryptionLevel::Required
        );
        assert_eq!(
            encryption_level(TlsMode::VerifyFull),
            EncryptionLevel::Required
        );

        assert!(!trust_server_certificate(TlsMode::Disable));
        assert!(trust_server_certificate(TlsMode::Prefer));
        assert!(trust_server_certificate(TlsMode::Require));
        assert!(!trust_server_certificate(TlsMode::VerifyFull));
    }

    #[test]
    fn builds_default_port_and_database() {
        let config = build_config(&profile("sql.internal"), &InMemorySecretStore::new())
            .expect("config must build");
        assert_eq!(config.get_addr(), "sql.internal:1433");
    }

    #[test]
    fn named_instance_uses_sql_browser_port() {
        let config = build_config(
            &profile("sql.internal\\SQLEXPRESS"),
            &InMemorySecretStore::new(),
        )
        .expect("config must build");
        assert_eq!(config.get_addr(), "sql.internal:1434");
    }

    #[test]
    fn explicit_port_overrides_defaults() {
        let mut profile = profile("sql.internal");
        profile.port = Some(15433);
        let config =
            build_config(&profile, &InMemorySecretStore::new()).expect("config must build");
        assert_eq!(config.get_addr(), "sql.internal:15433");

        let mut named = profile;
        named.host = "sql.internal\\SQLEXPRESS".to_string();
        named.port = Some(15434);
        let config = build_config(&named, &InMemorySecretStore::new()).expect("config must build");
        assert_eq!(config.get_addr(), "sql.internal:15434");
    }

    #[test]
    fn rejects_non_mssql_profiles() {
        let mut profile = profile("sql.internal");
        profile.kind = ServiceKind::Postgres;
        assert!(matches!(
            build_config(&profile, &InMemorySecretStore::new()),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn rejects_blank_host() {
        let profile = profile("  \\INSTANCE ");
        assert!(matches!(
            build_config(&profile, &InMemorySecretStore::new()),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn rejects_unsupported_authentication() {
        let mut profile = profile("sql.internal");
        profile.auth = AuthMethod::Kubeconfig {
            path: None,
            context: "default".to_string(),
        };
        assert!(matches!(
            build_config(&profile, &InMemorySecretStore::new()),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn windows_auth_fails_cleanly_off_windows() {
        let mut profile = profile("sql.internal");
        profile.auth = AuthMethod::WindowsAuth;
        match build_config(&profile, &InMemorySecretStore::new()) {
            Err(CoreError::Unsupported(message)) => {
                assert_eq!(
                    message,
                    "Windows Authentication is only supported on Windows"
                );
            }
            other => panic!("expected Unsupported, got {other:?}"),
        }
    }

    #[test]
    fn credentials_read_the_password_from_the_secret_store() {
        let mut profile = profile("sql.internal");
        let key = SecretKey::for_profile(profile.id);
        profile.auth = AuthMethod::Credentials {
            username: "sa".to_string(),
            secret_key: key.clone(),
        };
        let secrets = InMemorySecretStore::new();
        secrets.set(&key, "s3cret").expect("store secret");
        let config = build_config(&profile, &secrets).expect("config must build");
        assert_eq!(config.get_addr(), "sql.internal:1433");
    }

    #[test]
    fn missing_secret_is_treated_as_an_empty_password() {
        let profile = profile("sql.internal");
        let config = build_config(&profile, &InMemorySecretStore::new())
            .expect("config must build without a stored secret");
        assert_eq!(config.get_addr(), "sql.internal:1433");
    }
}
