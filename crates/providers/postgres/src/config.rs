//! Translation of a Kestrel [`ConnectionProfile`] into a `tokio-postgres` configuration.

use std::time::Duration;

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, ServiceKind, TlsMode as ProfileTlsMode,
};
use tokio_postgres::config::{Config, SslMode};

/// Default PostgreSQL port, mirroring the libpq default.
pub const DEFAULT_PORT: u16 = 5432;

/// Default database when the profile does not name one.
pub const DEFAULT_DATABASE: &str = "postgres";

/// Socket level connection timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Builds a `tokio-postgres` configuration from a profile and its resolved password.
///
/// Only `PostgreSQL` profiles using username/password authentication are accepted; the secret is
/// read from the keyring by the caller and passed in separately so it never touches the profile.
pub fn build_config(profile: &ConnectionProfile, password: Option<String>) -> CoreResult<Config> {
    if profile.kind != ServiceKind::Postgres {
        return Err(CoreError::InvalidProfile(format!(
            "the PostgreSQL provider cannot connect {} profiles",
            profile.kind.label()
        )));
    }

    let AuthMethod::Credentials { username, .. } = &profile.auth else {
        return Err(CoreError::InvalidProfile(
            "PostgreSQL requires username/password authentication".to_string(),
        ));
    };

    if profile.host.trim().is_empty() {
        return Err(CoreError::InvalidProfile(
            "host must not be empty".to_string(),
        ));
    }

    let database = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|database| !database.is_empty())
        .unwrap_or(DEFAULT_DATABASE);

    let mut config = Config::new();
    config
        .host(profile.host.trim())
        .port(profile.port.unwrap_or(DEFAULT_PORT))
        .dbname(database)
        .application_name("kestrel")
        .connect_timeout(CONNECT_TIMEOUT)
        .keepalives(true)
        .ssl_mode(ssl_mode(profile.tls))
        .user(username);

    if let Some(password) = password {
        config.password(password);
    }

    Ok(config)
}

/// Maps a profile TLS mode to the libpq-compatible `SslMode` used by `tokio-postgres`.
///
/// `Disable` and `Prefer` keep their libpq meanings. `Require` and `VerifyFull` both require an
/// encrypted connection; the certificate policy is selected separately by
/// [`crate::tls::make_connector`].
pub fn ssl_mode(mode: ProfileTlsMode) -> SslMode {
    match mode {
        ProfileTlsMode::Disable => SslMode::Disable,
        ProfileTlsMode::Prefer => SslMode::Prefer,
        ProfileTlsMode::Require | ProfileTlsMode::VerifyFull => SslMode::Require,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use kestrel_core::{AuthMethod, Environment, SecretKey};
    use tokio_postgres::config::{Host, SslMode};
    use uuid::Uuid;

    use super::*;

    fn credentials(username: &str) -> AuthMethod {
        AuthMethod::Credentials {
            username: username.to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        }
    }

    fn profile(host: &str, database: Option<&str>) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::Postgres,
            Environment::Dev,
            host,
            credentials("kestrel"),
        );
        profile.database = database.map(str::to_string);
        profile
    }

    #[allow(unreachable_patterns)]
    fn tcp_host(config: &Config) -> &str {
        match &config.get_hosts()[0] {
            Host::Tcp(host) => host,
            other => panic!("expected a TCP host, got {other:?}"),
        }
    }

    #[test]
    fn builds_libpq_like_configuration() {
        let config = build_config(&profile("db.internal", Some("app")), Some("s3cret".into()))
            .expect("config must build");

        assert_eq!(tcp_host(&config), "db.internal");
        assert_eq!(config.get_ports(), &[5432]);
        assert_eq!(config.get_dbname(), Some("app"));
        assert_eq!(config.get_user(), Some("kestrel"));
        assert_eq!(config.get_application_name(), Some("kestrel"));
        assert_eq!(config.get_connect_timeout(), Some(&CONNECT_TIMEOUT));
        assert!(config.get_keepalives());
        assert_eq!(config.get_password(), Some(&b"s3cret"[..]));
        assert_eq!(config.get_ssl_mode(), SslMode::Prefer);
    }

    #[test]
    fn defaults_port_and_database() {
        let config = build_config(&profile("localhost", None), None).expect("config must build");

        assert_eq!(config.get_ports(), &[DEFAULT_PORT]);
        assert_eq!(config.get_dbname(), Some(DEFAULT_DATABASE));
        assert_eq!(config.get_password(), None);
    }

    #[test]
    fn uses_explicit_port_and_trims_host() {
        let mut profile = profile("  db.internal  ", Some("  analytics  "));
        profile.port = Some(6543);
        let config = build_config(&profile, None).expect("config must build");

        assert_eq!(tcp_host(&config), "db.internal");
        assert_eq!(config.get_ports(), &[6543]);
        assert_eq!(config.get_dbname(), Some("analytics"));
    }

    #[test]
    fn blank_database_falls_back_to_default() {
        let config =
            build_config(&profile("localhost", Some("   ")), None).expect("config must build");
        assert_eq!(config.get_dbname(), Some(DEFAULT_DATABASE));
    }

    #[test]
    fn rejects_non_postgres_profiles() {
        let mut profile = profile("localhost", None);
        profile.kind = ServiceKind::Mssql;
        assert!(matches!(
            build_config(&profile, None),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn rejects_non_credentials_authentication() {
        let mut profile = profile("localhost", None);
        profile.auth = AuthMethod::WindowsAuth;
        assert!(matches!(
            build_config(&profile, None),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn rejects_blank_host() {
        let profile = profile("   ", None);
        assert!(matches!(
            build_config(&profile, None),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn connect_timeout_is_ten_seconds() {
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(10));
    }

    #[test]
    fn tls_mode_maps_to_libpq_ssl_mode() {
        assert_eq!(ssl_mode(ProfileTlsMode::Disable), SslMode::Disable);
        assert_eq!(ssl_mode(ProfileTlsMode::Prefer), SslMode::Prefer);
        assert_eq!(ssl_mode(ProfileTlsMode::Require), SslMode::Require);
        assert_eq!(ssl_mode(ProfileTlsMode::VerifyFull), SslMode::Require);
    }

    #[test]
    fn profile_tls_mode_reaches_the_configuration() {
        for (mode, expected) in [
            (ProfileTlsMode::Disable, SslMode::Disable),
            (ProfileTlsMode::Prefer, SslMode::Prefer),
            (ProfileTlsMode::Require, SslMode::Require),
            (ProfileTlsMode::VerifyFull, SslMode::Require),
        ] {
            let mut profile = profile("localhost", None);
            profile.tls = mode;
            let config = build_config(&profile, None).expect("config must build");
            assert_eq!(config.get_ssl_mode(), expected, "{mode:?}");
        }
    }
}
