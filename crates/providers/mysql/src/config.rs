//! Translation of a Kestrel [`ConnectionProfile`] into `mysql_async` options.
//!
//! The certificate policy follows the profile's [`TlsMode`] and matches the PostgreSQL provider:
//! `Prefer` and `Require` accept any certificate, `VerifyFull` validates the chain against the
//! platform root store and checks the host name.

use std::fmt;
use std::time::Duration;

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind, TlsMode,
};
use mysql_async::{Opts, OptsBuilder, SslOpts};
use rustls::RootCertStore;

/// Default MySQL port.
pub const DEFAULT_PORT: u16 = 3306;

/// Interval of TCP keepalive probes, so a vanished server does not hang a query forever.
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// Driver options together with the TLS policy they were built from.
#[derive(Clone)]
pub struct MySqlConfig {
    opts: Opts,
    tls: TlsMode,
}

impl MySqlConfig {
    /// Driver options for the first connection attempt.
    pub(crate) fn opts(&self) -> Opts {
        self.opts.clone()
    }

    /// Options without TLS, available only when the profile lets the server decide.
    pub(crate) fn plaintext_fallback(&self) -> Option<Opts> {
        (self.tls == TlsMode::Prefer).then(|| {
            OptsBuilder::from_opts(self.opts.clone())
                .ssl_opts(None::<SslOpts>)
                .into()
        })
    }

    /// Database new connections start in.
    pub fn database(&self) -> Option<&str> {
        self.opts.db_name()
    }

    /// Returns the configuration with `UPDATE` reporting matched instead of changed rows.
    pub(crate) fn with_found_rows(self) -> Self {
        Self {
            opts: OptsBuilder::from_opts(self.opts)
                .client_found_rows(true)
                .into(),
            tls: self.tls,
        }
    }

    /// Returns the configuration with another start database.
    pub fn with_database(self, database: &str) -> Self {
        Self {
            opts: OptsBuilder::from_opts(self.opts)
                .db_name(Some(database))
                .into(),
            tls: self.tls,
        }
    }
}

// The driver options contain the password, so they must never be printed.
impl fmt::Debug for MySqlConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MySqlConfig")
            .field("host", &self.opts.ip_or_hostname())
            .field("port", &self.opts.tcp_port())
            .field("database", &self.opts.db_name())
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

/// Builds driver options from a profile and its secret store.
///
/// Only MySQL profiles using username/password authentication are accepted.
pub fn build_config(
    profile: &ConnectionProfile,
    secrets: &dyn SecretStore,
) -> CoreResult<MySqlConfig> {
    if profile.kind != ServiceKind::MySql {
        return Err(CoreError::InvalidProfile(format!(
            "the MySQL provider cannot connect {} profiles",
            profile.kind.label()
        )));
    }

    let AuthMethod::Credentials {
        username,
        secret_key,
    } = &profile.auth
    else {
        return Err(CoreError::InvalidProfile(
            "MySQL requires username/password authentication".to_string(),
        ));
    };

    let host = profile.host.trim();
    if host.is_empty() {
        return Err(CoreError::InvalidProfile(
            "host must not be empty".to_string(),
        ));
    }

    let database = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|database| !database.is_empty());

    let opts = OptsBuilder::default()
        .ip_or_hostname(host)
        .tcp_port(profile.port.unwrap_or(DEFAULT_PORT))
        .user(Some(username))
        .pass(secrets.get(secret_key)?)
        .db_name(database)
        .ssl_opts(ssl_opts(profile.tls)?)
        .tcp_keepalive(Some(TCP_KEEPALIVE))
        // The driver would otherwise move local connections to the server's Unix socket, which
        // changes the account host MySQL matches and skips TLS.
        .prefer_socket(false)
        .stmt_cache_size(0)
        // Picks the server's default utf8mb4 collation, like the official command line client.
        .init(vec!["SET NAMES utf8mb4"])
        .into();

    Ok(MySqlConfig {
        opts,
        tls: profile.tls,
    })
}

/// Maps a profile TLS mode to driver options; `None` disables TLS.
fn ssl_opts(mode: TlsMode) -> CoreResult<Option<SslOpts>> {
    match mode {
        TlsMode::Disable => Ok(None),
        TlsMode::Prefer | TlsMode::Require => Ok(Some(
            SslOpts::default().with_danger_accept_invalid_certs(true),
        )),
        TlsMode::VerifyFull => Ok(Some(
            SslOpts::default()
                .with_disable_built_in_roots(true)
                .with_root_certs(platform_roots()?.into_iter().map(Into::into).collect()),
        )),
    }
}

/// Loads the platform root certificates as DER, skipping the ones rustls cannot use.
///
/// The driver rejects the whole set when a single certificate is unusable.
fn platform_roots() -> CoreResult<Vec<Vec<u8>>> {
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        tracing::warn!("failed to load a platform root certificate: {error}");
    }

    let mut store = RootCertStore::empty();
    let roots: Vec<Vec<u8>> = native
        .certs
        .into_iter()
        .filter(|cert| store.add(cert.clone()).is_ok())
        .map(|cert| cert.to_vec())
        .collect();
    if roots.is_empty() {
        return Err(CoreError::Internal(
            "no trusted root certificates were loaded from the platform certificate store"
                .to_string(),
        ));
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use kestrel_core::{Environment, InMemorySecretStore, SecretKey};
    use uuid::Uuid;

    use super::*;

    fn profile(host: &str) -> ConnectionProfile {
        ConnectionProfile::new(
            "shop",
            ServiceKind::MySql,
            Environment::Dev,
            host,
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn build(profile: &ConnectionProfile) -> CoreResult<MySqlConfig> {
        build_config(profile, &InMemorySecretStore::new())
    }

    #[test]
    fn builds_options_with_defaults() {
        let mut profile = profile("  db.internal ");
        profile.port = None;
        profile.database = Some("   ".to_string());
        let config = build(&profile).expect("config must build");
        assert_eq!(config.opts.ip_or_hostname(), "db.internal");
        assert_eq!(config.opts.tcp_port(), DEFAULT_PORT);
        assert_eq!(config.opts.user(), Some("kestrel"));
        assert_eq!(config.opts.pass(), None);
        assert_eq!(config.database(), None);
        assert!(!config.opts.prefer_socket());
        assert!(config.opts.local_infile_handler().is_none());
    }

    #[test]
    fn keeps_explicit_port_and_database() {
        let mut profile = profile("db.internal");
        profile.port = Some(33306);
        profile.database = Some(" shop ".to_string());
        let config = build(&profile).expect("config must build");
        assert_eq!(config.opts.tcp_port(), 33306);
        assert_eq!(config.database(), Some("shop"));
        assert_eq!(config.with_database("other").database(), Some("other"));
    }

    #[test]
    fn password_comes_from_the_secret_store_and_is_never_printed() {
        let profile = profile("db.internal");
        let key = profile.auth.secret_key().expect("secret key").clone();
        let secrets = InMemorySecretStore::new();
        secrets.set(&key, "s3cret-value").expect("store secret");
        let config = build_config(&profile, &secrets).expect("config must build");
        assert_eq!(config.opts.pass(), Some("s3cret-value"));
        assert!(!format!("{config:?}").contains("s3cret-value"));
    }

    #[test]
    fn only_prefer_may_fall_back_to_plaintext() {
        for (mode, encrypted, fallback) in [
            (TlsMode::Disable, false, false),
            (TlsMode::Prefer, true, true),
            (TlsMode::Require, true, false),
        ] {
            let mut profile = profile("db.internal");
            profile.tls = mode;
            let config = build(&profile).expect("config must build");
            assert_eq!(config.opts.ssl_opts().is_some(), encrypted, "{mode:?}");
            let plaintext = config.plaintext_fallback();
            assert_eq!(plaintext.is_some(), fallback, "{mode:?}");
            assert!(plaintext.is_none_or(|opts| opts.ssl_opts().is_none()));
        }
    }

    #[test]
    fn verify_full_validates_against_the_platform_store() {
        // Minimal containers may not have a usable platform store. That is a hard error, never a
        // silent downgrade.
        match ssl_opts(TlsMode::VerifyFull) {
            Ok(Some(opts)) => {
                assert!(!opts.accept_invalid_certs());
                assert!(!opts.skip_domain_validation());
                assert!(opts.disable_built_in_roots());
                assert!(!opts.root_certs().is_empty());
            }
            Ok(None) => panic!("verify-full must never disable TLS"),
            Err(err) => assert!(matches!(err, CoreError::Internal(_)), "{err:?}"),
        }
    }

    #[test]
    fn rejects_unusable_profiles() {
        let mut other_kind = profile("db.internal");
        other_kind.kind = ServiceKind::Postgres;
        let mut other_auth = profile("db.internal");
        other_auth.auth = AuthMethod::WindowsAuth;
        for profile in [other_kind, other_auth, profile("   ")] {
            assert!(matches!(build(&profile), Err(CoreError::InvalidProfile(_))));
        }
    }
}
