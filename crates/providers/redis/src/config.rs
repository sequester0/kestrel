//! Translation of a Kestrel [`ConnectionProfile`] into a `redis` endpoint.
//!
//! Kestrel's Redis profiles are plaintext only: [`ServiceKind::supports_tls_mode`] is `false` for
//! Redis and the `redis` crate is compiled with zero TLS features. A `rediss://` URL is therefore
//! rejected instead of silently downgrading to plaintext.

use std::fmt;

use kestrel_core::{
    AuthMethod, ConnectionProfile, CoreError, CoreResult, SecretStore, ServiceKind,
};
use redis::{
    ConnectionAddr, ConnectionInfo, IntoConnectionInfo, ProtocolVersion, RedisConnectionInfo,
};

/// Default Redis port, used when neither the host nor the profile specifies one.
pub const DEFAULT_PORT: u16 = 6379;

/// Number of logical databases reported when `CONFIG GET databases` is unavailable.
///
/// `CONFIG GET` is disabled on many managed Redis services, so
/// [`KeyValueProvider::list_databases`](kestrel_core::KeyValueProvider::list_databases)
/// falls back to the historical default instead of failing the whole listing.
pub const DEFAULT_DATABASES: u32 = 16;

/// Credentials used to authenticate a Redis connection.
///
/// Redis 6 ACL users have both a user name and a password; password-only deployments (the implicit
/// `default` user) leave `username` as `None`.
#[derive(Clone, PartialEq, Eq)]
pub struct RedisAuth {
    /// ACL user name. `None` authenticates with a password only.
    pub username: Option<String>,
    /// Password. `None` connects without `AUTH`.
    pub password: Option<String>,
}

impl RedisAuth {
    /// Creates credentials, normalizing blank values to `None`.
    pub fn new(username: Option<String>, password: Option<String>) -> Self {
        Self {
            username: username
                .map(|username| username.trim().to_string())
                .filter(|username| !username.is_empty()),
            password: password.filter(|password| !password.is_empty()),
        }
    }
}

impl fmt::Debug for RedisAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Provider errors and logs include this type: never print the password.
        f.debug_struct("RedisAuth")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Resolved network endpoint and credentials of a Redis profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedisEndpoint {
    host: String,
    port: u16,
    db: u32,
    auth: RedisAuth,
}

impl RedisEndpoint {
    /// Creates an endpoint from already resolved parts.
    pub fn new(host: impl Into<String>, port: u16, db: u32, auth: RedisAuth) -> Self {
        Self {
            host: host.into(),
            port,
            db,
            auth,
        }
    }

    /// Resolves the endpoint and credentials of `profile`.
    ///
    /// The profile's default database comes from [`ConnectionProfile::database`] (parsed as a
    /// `u32`, falling back to `0`). Credentials resolve through `secrets` and an empty user name
    /// yields password-only authentication.
    pub fn from_profile(
        profile: &ConnectionProfile,
        secrets: &dyn SecretStore,
    ) -> CoreResult<Self> {
        if profile.kind != ServiceKind::Redis {
            return Err(CoreError::InvalidProfile(format!(
                "the Redis provider cannot connect {} profiles",
                profile.kind.label()
            )));
        }

        let raw = profile.host.trim();
        if raw.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }

        if starts_with_ignore_ascii_case(raw, "rediss://") {
            return Err(CoreError::InvalidProfile(
                "Redis TLS is not supported by Kestrel".to_string(),
            ));
        }

        let authority = raw
            .strip_prefix("redis://")
            .or_else(|| starts_with_ignore_ascii_case(raw, "redis://").then(|| &raw[8..]))
            .unwrap_or(raw);
        if authority.contains("://") {
            let scheme = authority.split_once("://").map_or("", |(scheme, _)| scheme);
            return Err(CoreError::InvalidProfile(format!(
                "unsupported URL scheme `{scheme}`; use a plain host name or redis://"
            )));
        }
        if authority.contains('@') {
            return Err(CoreError::InvalidProfile(
                "host must not embed credentials; use the username/password fields".to_string(),
            ));
        }

        let (authority, path_db) = match authority.split_once('/') {
            Some((authority, path)) => (authority, path.trim().parse::<u32>().ok()),
            None => (authority, None),
        };
        let (host, explicit_port) = split_host_port(authority);
        let host = host.trim();
        if host.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must include a host name".to_string(),
            ));
        }

        let port = explicit_port.or(profile.port).unwrap_or(DEFAULT_PORT);
        let db = parse_database(profile.database.as_deref())
            .or(path_db)
            .unwrap_or(0);
        let auth = resolve_auth(profile, secrets)?;

        Ok(Self {
            host: host.to_string(),
            port,
            db,
            auth,
        })
    }

    /// Host name the provider connects to. IPv6 literals keep their brackets.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// TCP port the provider connects to.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Default logical database index of the profile.
    pub fn database(&self) -> u32 {
        self.db
    }

    /// Credentials, for tests and diagnostics. The password is already redacted by `Debug`.
    pub fn auth(&self) -> &RedisAuth {
        &self.auth
    }

    /// Builds the driver connection info for one logical database.
    ///
    /// Passing `db` explicitly lets
    /// [`KeyValueProvider::for_database`](kestrel_core::KeyValueProvider::for_database) open a
    /// `ConnectionManager` that is already `SELECT`ed into the requested database, which is
    /// required because a `ConnectionManager` multiplexes commands over one connection.
    pub fn connection_info(&self, db: u32) -> ConnectionInfo {
        let mut redis = RedisConnectionInfo::default()
            .set_db(i64::from(db))
            .set_protocol(ProtocolVersion::RESP2);
        if let Some(username) = &self.auth.username {
            redis = redis.set_username(username);
        }
        if let Some(password) = &self.auth.password {
            redis = redis.set_password(password);
        }

        // A TCP address always converts into connection info without an error.
        ConnectionAddr::Tcp(self.host.clone(), self.port)
            .into_connection_info()
            .expect("a TCP connection address is always valid")
            .set_redis_settings(redis)
    }

    /// Password-free URL suitable for logs and UI headers (`redis://host:port/db`).
    pub fn url(&self) -> String {
        self.url_for(self.db)
    }

    /// Password-free URL of one logical database.
    pub fn url_for(&self, db: u32) -> String {
        let host = if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        format!("redis://{host}:{}/{db}", self.port)
    }
}

/// Parses a logical database index, returning `None` for blank or invalid values.
pub fn parse_database(database: Option<&str>) -> Option<u32> {
    database
        .map(str::trim)
        .filter(|database| !database.is_empty())
        .and_then(|database| database.parse::<u32>().ok())
}

/// Resolves Redis credentials from the profile's auth method.
fn resolve_auth(profile: &ConnectionProfile, secrets: &dyn SecretStore) -> CoreResult<RedisAuth> {
    match &profile.auth {
        AuthMethod::Credentials {
            username,
            secret_key,
        } => {
            let password = secrets
                .get(secret_key)?
                .ok_or_else(|| CoreError::SecretNotFound(secret_key.to_string()))?;
            Ok(RedisAuth::new(Some(username.clone()), Some(password)))
        }
        other => Err(CoreError::InvalidProfile(format!(
            "the Redis provider requires username/password authentication, got {}",
            other.kind().label()
        ))),
    }
}

/// Case-insensitive ASCII prefix check that never slices inside a UTF-8 character.
fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// Splits `authority` into host (brackets kept for IPv6) and an optional explicit port.
fn split_host_port(authority: &str) -> (&str, Option<u16>) {
    if let Some(offset) = authority.strip_prefix('[').and_then(|rest| rest.find(']')) {
        // `offset` is relative to the text after `[`; the closing bracket is one byte later.
        let closing = offset + 1;
        let host = &authority[..=closing];
        let port = authority[closing + 1..]
            .strip_prefix(':')
            .and_then(|port| port.parse::<u16>().ok());
        return (host, port);
    }

    if authority.matches(':').count() > 1 {
        // A bare IPv6 literal (`::1`) must not be mistaken for `host:port`.
        return (authority, None);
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

#[cfg(test)]
mod tests {
    use kestrel_core::{ConnectionProfile, Environment, InMemorySecretStore, SecretKey, TlsMode};
    use uuid::Uuid;

    use super::*;

    fn profile(host: &str, database: Option<&str>) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "cache",
            ServiceKind::Redis,
            Environment::Dev,
            host,
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.database = database.map(str::to_string);
        profile
    }

    fn store_for(profile: &ConnectionProfile, secret: &str) -> InMemorySecretStore {
        let store = InMemorySecretStore::new();
        let key = profile
            .auth
            .secret_key()
            .expect("credentials store a secret");
        store.set(key, secret).unwrap();
        store
    }

    #[test]
    fn bare_host_uses_the_default_redis_port() {
        let profile = profile("redis.internal", None);
        let secrets = store_for(&profile, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();

        assert_eq!(endpoint.host(), "redis.internal");
        assert_eq!(endpoint.port(), DEFAULT_PORT);
        assert_eq!(endpoint.database(), 0);
        assert_eq!(endpoint.url(), "redis://redis.internal:6379/0");
    }

    #[test]
    fn profile_port_and_database_are_applied() {
        let mut profile = profile("redis.internal", Some(" 3 "));
        profile.port = Some(6380);
        let secrets = store_for(&profile, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();

        assert_eq!(endpoint.port(), 6380);
        assert_eq!(endpoint.database(), 3);
        assert_eq!(endpoint.url(), "redis://redis.internal:6380/3");
        assert_eq!(endpoint.connection_info(7).redis_settings().db(), 7);
    }

    #[test]
    fn explicit_port_and_database_in_the_url_are_honored() {
        let from_url = profile("redis://redis.internal:6390/5", None);
        let secrets = store_for(&from_url, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&from_url, &secrets).unwrap();

        assert_eq!(endpoint.host(), "redis.internal");
        assert_eq!(endpoint.port(), 6390);
        assert_eq!(endpoint.database(), 5);

        let profile_database_wins = profile("redis://redis.internal:6390/5", Some("2"));
        let secrets = store_for(&profile_database_wins, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile_database_wins, &secrets).unwrap();
        assert_eq!(endpoint.database(), 2);
    }

    #[test]
    fn blank_or_invalid_database_falls_back_to_zero() {
        assert_eq!(parse_database(None), None);
        assert_eq!(parse_database(Some("")), None);
        assert_eq!(parse_database(Some("  ")), None);
        assert_eq!(parse_database(Some("nope")), None);
        assert_eq!(parse_database(Some("-1")), None);
        assert_eq!(parse_database(Some(" 12 ")), Some(12));

        let profile = profile("redis.internal", Some("nope"));
        let secrets = store_for(&profile, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();
        assert_eq!(endpoint.database(), 0);
    }

    #[test]
    fn blank_username_means_password_only_auth() {
        let mut profile = profile("redis.internal", None);
        profile.auth = AuthMethod::Credentials {
            username: "   ".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
        let secrets = store_for(&profile, "only-a-password");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();

        let info = endpoint.connection_info(0);
        assert_eq!(info.redis_settings().username(), None);
        assert_eq!(info.redis_settings().password(), Some("only-a-password"));
    }

    #[test]
    fn acl_username_and_password_are_both_forwarded() {
        let profile = profile("redis.internal", None);
        let secrets = store_for(&profile, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();

        let info = endpoint.connection_info(2);
        assert_eq!(info.redis_settings().username(), Some("app"));
        assert_eq!(info.redis_settings().password(), Some("s3cret"));
        assert_eq!(info.redis_settings().db(), 2);
        assert_eq!(info.redis_settings().protocol(), ProtocolVersion::RESP2);
        assert_eq!(
            info.addr(),
            &ConnectionAddr::Tcp("redis.internal".to_string(), DEFAULT_PORT)
        );
    }

    #[test]
    fn empty_password_skips_auth() {
        let profile = profile("redis.internal", None);
        let secrets = store_for(&profile, "");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();
        assert!(endpoint.auth().password.is_none());
        assert!(
            endpoint
                .connection_info(0)
                .redis_settings()
                .password()
                .is_none()
        );
    }

    #[test]
    fn debug_output_redacts_the_password() {
        let profile = profile("redis.internal", None);
        let secrets = store_for(&profile, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();

        let debug = format!("{endpoint:?}");
        assert!(debug.contains("app"));
        assert!(!debug.contains("s3cret"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn missing_secret_is_reported() {
        let profile = profile("redis.internal", None);
        let secrets = InMemorySecretStore::new();
        let err = RedisEndpoint::from_profile(&profile, &secrets).unwrap_err();
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }

    #[test]
    fn tls_and_unsupported_schemes_are_rejected() {
        let secrets = InMemorySecretStore::new();

        let tls = profile("rediss://redis.internal:6379", None);
        assert!(matches!(
            RedisEndpoint::from_profile(&tls, &secrets),
            Err(CoreError::InvalidProfile(message)) if message.contains("TLS")
        ));

        let other = profile("http://redis.internal", None);
        assert!(matches!(
            RedisEndpoint::from_profile(&other, &secrets),
            Err(CoreError::InvalidProfile(_))
        ));

        let embedded_credentials = profile("redis://app:s3cret@redis.internal", None);
        assert!(matches!(
            RedisEndpoint::from_profile(&embedded_credentials, &secrets),
            Err(CoreError::InvalidProfile(_))
        ));

        let empty = profile("   ", None);
        assert!(matches!(
            RedisEndpoint::from_profile(&empty, &secrets),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn non_redis_profiles_are_rejected() {
        let mut profile = profile("redis.internal", None);
        profile.kind = ServiceKind::Postgres;
        let secrets = store_for(&profile, "s3cret");
        assert!(matches!(
            RedisEndpoint::from_profile(&profile, &secrets),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn ipv6_hosts_keep_their_brackets() {
        let mut profile = profile("[::1]", None);
        profile.port = Some(6380);
        let secrets = store_for(&profile, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();

        assert_eq!(endpoint.host(), "[::1]");
        assert_eq!(endpoint.url(), "redis://[::1]:6380/0");
    }

    #[test]
    fn bare_ipv6_hosts_are_not_mistaken_for_ports() {
        let profile = profile("::1", None);
        let secrets = store_for(&profile, "s3cret");
        let endpoint = RedisEndpoint::from_profile(&profile, &secrets).unwrap();

        assert_eq!(endpoint.host(), "::1");
        assert_eq!(endpoint.port(), DEFAULT_PORT);
        assert_eq!(endpoint.url(), "redis://[::1]:6379/0");
    }

    #[test]
    fn url_building_is_stable() {
        let endpoint = RedisEndpoint::new(
            "redis.internal",
            6379,
            4,
            RedisAuth::new(Some("app".to_string()), Some("secret".to_string())),
        );
        assert_eq!(endpoint.url(), "redis://redis.internal:6379/4");
        assert!(!endpoint.url().contains("secret"));
    }

    #[test]
    fn redis_profiles_do_not_support_tls_mode() {
        // Guards the dependency rule: the crate has no TLS features, so a profile must never ask
        // for a TLS transport.
        assert!(!ServiceKind::Redis.supports_tls_mode());
        let mut profile = profile("redis.internal", None);
        profile.tls = TlsMode::VerifyFull;
        let secrets = store_for(&profile, "s3cret");
        assert!(RedisEndpoint::from_profile(&profile, &secrets).is_ok());
    }
}
