//! Connection profiles: the user-facing description of a service connection.
//!
//! Profiles never contain secret material. Passwords and API tokens live in the OS keyring and
//! are referenced indirectly through [`SecretKey`].

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{CoreError, CoreResult};

/// Schema version written next to the persisted profile list.
pub const PROFILE_SCHEMA_VERSION: u32 = 1;

/// Deployment environment a profile points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Environment {
    /// Local or shared development environment.
    Dev,
    /// Staging/QA environment.
    Test,
    /// Production. Opens read-only by default.
    Prod,
}

impl Environment {
    /// Every environment, in display order.
    pub const ALL: [Self; 3] = [Self::Dev, Self::Test, Self::Prod];

    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Dev => "Dev",
            Self::Test => "Test",
            Self::Prod => "Prod",
        }
    }

    /// Whether connections in this environment start in read-only mode.
    pub fn default_read_only(self) -> bool {
        matches!(self, Self::Prod)
    }
}

impl fmt::Display for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// TLS enforcement mode used when a profile connects to a service.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    /// Never negotiate TLS.
    Disable,
    /// Use TLS when the server offers it and fall back to plaintext otherwise.
    #[default]
    Prefer,
    /// Require TLS but do not verify the server certificate chain.
    Require,
    /// Require TLS and verify the full certificate chain and host name.
    VerifyFull,
}

impl TlsMode {
    /// Every mode, in display order.
    pub const ALL: [Self; 4] = [Self::Disable, Self::Prefer, Self::Require, Self::VerifyFull];

    /// Human readable label used by the UI.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Disable => "Disable",
            Self::Prefer => "Prefer",
            Self::Require => "Require",
            Self::VerifyFull => "Verify Full",
        }
    }
}

impl fmt::Display for TlsMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Kinds of infrastructure service Kestrel can connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ServiceKind {
    /// PostgreSQL.
    Postgres,
    /// Microsoft SQL Server.
    Mssql,
    /// MySQL, MariaDB and other servers speaking the MySQL protocol.
    MySql,
    /// Kubernetes / Rancher cluster.
    Kubernetes,
    /// Redis.
    Redis,
    /// RabbitMQ management API.
    RabbitMq,
    /// MinIO (S3 compatible object storage).
    Minio,
    /// Jenkins CI.
    Jenkins,
    /// MongoDB document database.
    MongoDb,
}

impl ServiceKind {
    /// Every supported service kind.
    pub const ALL: [Self; 9] = [
        Self::Postgres,
        Self::Mssql,
        Self::MySql,
        Self::Kubernetes,
        Self::Redis,
        Self::RabbitMq,
        Self::Minio,
        Self::Jenkins,
        Self::MongoDb,
    ];

    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::Mssql => "MSSQL",
            Self::MySql => "MySQL / MariaDB",
            Self::Kubernetes => "Kubernetes",
            Self::Redis => "Redis",
            Self::RabbitMq => "RabbitMQ",
            Self::Minio => "MinIO",
            Self::Jenkins => "Jenkins",
            Self::MongoDb => "MongoDB",
        }
    }

    /// Default network port for the service, if it has one.
    pub fn default_port(self) -> Option<u16> {
        match self {
            Self::Postgres => Some(5432),
            Self::Mssql => Some(1433),
            Self::MySql => Some(3306),
            Self::Kubernetes => None,
            Self::Redis => Some(6379),
            Self::RabbitMq => Some(15672),
            Self::Minio => Some(9000),
            Self::Jenkins => Some(8080),
            Self::MongoDb => Some(27017),
        }
    }

    /// Whether profiles of this kind honor [`TlsMode`].
    ///
    /// The other services either speak plaintext by design (Redis, RabbitMQ, MinIO) or use their
    /// own transport (Kubernetes, Jenkins), so the field is ignored for them.
    pub fn supports_tls_mode(&self) -> bool {
        matches!(
            *self,
            Self::Postgres | Self::Mssql | Self::MySql | Self::MongoDb
        )
    }

    /// Whether a credentials profile may omit the username.
    ///
    /// Redis ACL users may be password-only and MongoDB supports unauthenticated connections and
    /// mechanisms where the username is optional, so both accept an empty username.
    pub fn allows_empty_username(self) -> bool {
        matches!(self, Self::Redis | Self::MongoDb)
    }

    /// Authentication methods this service kind accepts.
    pub fn supported_auth(self) -> &'static [AuthKind] {
        match self {
            Self::Postgres => &[AuthKind::Credentials],
            Self::Mssql => &[AuthKind::WindowsAuth, AuthKind::Credentials],
            Self::MySql => &[AuthKind::Credentials],
            Self::Kubernetes => &[AuthKind::Kubeconfig, AuthKind::ApiToken],
            Self::Redis => &[AuthKind::Credentials],
            Self::RabbitMq => &[AuthKind::Credentials],
            Self::Minio => &[AuthKind::Credentials],
            Self::Jenkins => &[AuthKind::ApiToken],
            Self::MongoDb => &[AuthKind::Credentials],
        }
    }
}

impl fmt::Display for ServiceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Discriminant of [`AuthMethod`], used for validation and UI selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    /// Windows integrated authentication (SSPI/NTLM).
    WindowsAuth,
    /// Use an existing kubeconfig file/context.
    Kubeconfig,
    /// Bearer/API token, optionally paired with a username.
    ApiToken,
    /// Username and password.
    Credentials,
}

impl AuthKind {
    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::WindowsAuth => "Windows Authentication",
            Self::Kubeconfig => "Kubeconfig",
            Self::ApiToken => "API Token",
            Self::Credentials => "Username & Password",
        }
    }
}

impl fmt::Display for AuthKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Identifier of a secret stored in the OS keyring.
///
/// This is a *key*, never the secret itself, so it is safe to serialize next to the profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretKey(String);

impl SecretKey {
    /// Keyring entry name for a profile's secret.
    pub fn for_profile(id: Uuid) -> Self {
        Self(format!("profile:{id}"))
    }

    /// Keyring entry name for the default AI provider's API key.
    pub fn for_ai() -> Self {
        Self(crate::ai::AI_API_KEY_SECRET.to_string())
    }

    /// Borrow the underlying keyring entry name.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a profile authenticates against its service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthMethod {
    /// Windows integrated authentication (MSSQL SSPI).
    WindowsAuth,
    /// Use an existing kubeconfig file and context.
    Kubeconfig {
        /// Optional explicit path; `None` means `~/.kube/config`.
        path: Option<String>,
        /// Kubeconfig context name.
        context: String,
    },
    /// Bearer/API token, optionally paired with a username (Jenkins uses both).
    ApiToken {
        /// Optional username (required by Jenkins Basic Auth).
        username: Option<String>,
        /// Keyring entry holding the token.
        secret_key: SecretKey,
    },
    /// Username and password.
    Credentials {
        /// Username. May be empty for Redis password-only ACL users.
        username: String,
        /// Keyring entry holding the password.
        secret_key: SecretKey,
    },
}

impl AuthMethod {
    /// Discriminant of this authentication method.
    pub fn kind(&self) -> AuthKind {
        match self {
            Self::WindowsAuth => AuthKind::WindowsAuth,
            Self::Kubeconfig { .. } => AuthKind::Kubeconfig,
            Self::ApiToken { .. } => AuthKind::ApiToken,
            Self::Credentials { .. } => AuthKind::Credentials,
        }
    }

    /// Keyring entry holding the secret, if this method uses one.
    pub fn secret_key(&self) -> Option<&SecretKey> {
        match self {
            Self::WindowsAuth | Self::Kubeconfig { .. } => None,
            Self::ApiToken { secret_key, .. } | Self::Credentials { secret_key, .. } => {
                Some(secret_key)
            }
        }
    }
}

/// Optional accent color used to visually group connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionColor {
    /// Rose.
    Rose,
    /// Amber.
    Amber,
    /// Emerald.
    Emerald,
    /// Sky.
    Sky,
    /// Violet.
    Violet,
    /// Orange.
    Orange,
    /// Teal.
    Teal,
}

impl ConnectionColor {
    /// Every color, in display order.
    pub const ALL: &'static [ConnectionColor] = &[
        Self::Rose,
        Self::Amber,
        Self::Emerald,
        Self::Sky,
        Self::Violet,
        Self::Orange,
        Self::Teal,
    ];

    /// Human readable label used by the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Rose => "Rose",
            Self::Amber => "Amber",
            Self::Emerald => "Emerald",
            Self::Sky => "Sky",
            Self::Violet => "Violet",
            Self::Orange => "Orange",
            Self::Teal => "Teal",
        }
    }
}

/// Persisted description of a connection. Contains no secret material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionProfile {
    /// Stable identifier; also derives the default secret key.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Service the profile connects to.
    pub kind: ServiceKind,
    /// Deployment environment the service belongs to.
    pub environment: Environment,
    /// Whether write operations are blocked for this profile.
    pub read_only: bool,
    /// Host name or URL.
    pub host: String,
    /// Network port. Defaults to the service's default port.
    pub port: Option<u16>,
    /// Optional database, bucket, namespace or similar sub-resource.
    pub database: Option<String>,
    /// MongoDB authentication database (`authSource` URI parameter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_source: Option<String>,
    /// Databases shown in the explorer for SQL connections.
    ///
    /// `None` shows every database (including ones created later); `Some` restricts the tree to
    /// the listed names plus the connection's default database, which is always visible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_databases: Option<Vec<String>>,
    /// Authentication method.
    pub auth: AuthMethod,
    /// TLS enforcement mode. Only meaningful for kinds where
    /// [`ServiceKind::supports_tls_mode`] is true.
    #[serde(default)]
    pub tls: TlsMode,
    /// Free-form tags for filtering.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional accent color used to visually group connections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<ConnectionColor>,
}

impl ConnectionProfile {
    /// Creates a profile with environment defaults and the service's default port.
    pub fn new(
        name: impl Into<String>,
        kind: ServiceKind,
        environment: Environment,
        host: impl Into<String>,
        auth: AuthMethod,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            kind,
            environment,
            read_only: environment.default_read_only(),
            host: host.into(),
            port: kind.default_port(),
            database: None,
            auth_source: None,
            visible_databases: None,
            auth,
            tls: TlsMode::Prefer,
            tags: Vec::new(),
            color: None,
        }
    }

    /// Validates the user-editable fields before a profile is persisted or used.
    pub fn validate(&self) -> CoreResult<()> {
        if self.name.trim().is_empty() {
            return Err(CoreError::InvalidProfile(
                "name must not be empty".to_string(),
            ));
        }

        let uses_kubeconfig = matches!(self.auth, AuthMethod::Kubeconfig { .. });
        if !uses_kubeconfig && self.host.trim().is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }

        if !self.kind.supported_auth().contains(&self.auth.kind()) {
            return Err(CoreError::InvalidProfile(format!(
                "{} does not support {} authentication",
                self.kind.label(),
                self.auth.kind().label()
            )));
        }

        if self.kind == ServiceKind::MongoDb && crate::mongo_uri::is_mongo_uri(&self.host) {
            if crate::mongo_uri::has_userinfo(&self.host) {
                return Err(CoreError::InvalidProfile(
                    "MongoDB URIs must not contain a username or password; enter credentials in \
                     the credential fields instead"
                        .to_string(),
                ));
            }
            crate::mongo_uri::hosts(&self.host).map_err(|message| {
                CoreError::InvalidProfile(format!("invalid MongoDB URI: {message}"))
            })?;
        }

        // Kubernetes API tokens are bearer credentials: sending one over plaintext would leak it
        // to anyone on the path and lets a man-in-the-middle impersonate the API server.
        if self.kind == ServiceKind::Kubernetes
            && matches!(self.auth, AuthMethod::ApiToken { .. })
            && self.tls == TlsMode::Disable
        {
            return Err(CoreError::InvalidProfile(
                "Kubernetes API token authentication requires TLS".to_string(),
            ));
        }

        match &self.auth {
            AuthMethod::WindowsAuth | AuthMethod::ApiToken { .. } => {}
            AuthMethod::Kubeconfig { context, .. } => {
                if context.trim().is_empty() {
                    return Err(CoreError::InvalidProfile(
                        "kubeconfig context must not be empty".to_string(),
                    ));
                }
            }
            AuthMethod::Credentials { username, .. } => {
                // Redis ACL users may be password-only (the implicit "default" user) and MongoDB
                // permits empty usernames for unauthenticated connections, so an empty username
                // is accepted there.
                if username.trim().is_empty() && !self.kind.allows_empty_username() {
                    return Err(CoreError::InvalidProfile(
                        "username must not be empty".to_string(),
                    ));
                }
            }
        }

        Ok(())
    }

    /// Combines the profile's stored flag with an ad-hoc UI request.
    pub fn effective_read_only(&self, requested: bool) -> bool {
        self.read_only || requested
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(username: &str) -> AuthMethod {
        AuthMethod::Credentials {
            username: username.to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        }
    }

    fn postgres_profile() -> ConnectionProfile {
        ConnectionProfile::new(
            "primary",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            credentials("postgres"),
        )
    }

    #[test]
    fn environment_constants_and_labels() {
        assert_eq!(Environment::ALL.len(), 3);
        assert_eq!(Environment::Dev.label(), "Dev");
        assert_eq!(Environment::Test.label(), "Test");
        assert_eq!(Environment::Prod.label(), "Prod");
        assert_eq!(Environment::Prod.to_string(), "Prod");
    }

    #[test]
    fn only_prod_defaults_to_read_only() {
        assert!(Environment::Prod.default_read_only());
        assert!(!Environment::Dev.default_read_only());
        assert!(!Environment::Test.default_read_only());
    }

    #[test]
    fn new_profile_uses_environment_and_service_defaults() {
        let profile = ConnectionProfile::new(
            "prod pg",
            ServiceKind::Postgres,
            Environment::Prod,
            "db.internal",
            credentials("app"),
        );

        assert!(profile.read_only);
        assert_eq!(profile.port, Some(5432));
        assert_eq!(profile.database, None);
        assert!(profile.tags.is_empty());
        assert_ne!(profile.id, Uuid::nil());

        let dev = ConnectionProfile::new(
            "dev pg",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            credentials("app"),
        );
        assert!(!dev.read_only);
    }

    #[test]
    fn effective_read_only_is_sticky() {
        let mut profile = postgres_profile();
        assert!(!profile.effective_read_only(false));
        assert!(profile.effective_read_only(true));

        profile.read_only = true;
        assert!(profile.effective_read_only(false));
        assert!(profile.effective_read_only(true));
    }

    #[test]
    fn service_kinds_expose_ports_and_auth() {
        assert_eq!(ServiceKind::ALL.len(), 9);
        assert_eq!(ServiceKind::Postgres.default_port(), Some(5432));
        assert_eq!(ServiceKind::Mssql.default_port(), Some(1433));
        assert_eq!(ServiceKind::MySql.default_port(), Some(3306));
        assert_eq!(
            ServiceKind::MySql.supported_auth(),
            &[AuthKind::Credentials]
        );
        assert_eq!(ServiceKind::Kubernetes.default_port(), None);
        assert_eq!(ServiceKind::Redis.default_port(), Some(6379));
        assert_eq!(ServiceKind::RabbitMq.default_port(), Some(15672));
        assert_eq!(ServiceKind::Minio.default_port(), Some(9000));
        assert_eq!(ServiceKind::Jenkins.default_port(), Some(8080));
        assert_eq!(ServiceKind::MongoDb.default_port(), Some(27017));
        assert_eq!(ServiceKind::MongoDb.label(), "MongoDB");
        assert_eq!(ServiceKind::MySql.label(), "MySQL / MariaDB");

        assert_eq!(
            ServiceKind::Postgres.supported_auth(),
            &[AuthKind::Credentials]
        );
        assert_eq!(
            ServiceKind::Mssql.supported_auth(),
            &[AuthKind::WindowsAuth, AuthKind::Credentials]
        );
        assert_eq!(
            ServiceKind::Kubernetes.supported_auth(),
            &[AuthKind::Kubeconfig, AuthKind::ApiToken]
        );
        assert_eq!(ServiceKind::Jenkins.supported_auth(), &[AuthKind::ApiToken]);
        assert_eq!(
            ServiceKind::Redis.supported_auth(),
            &[AuthKind::Credentials]
        );
        assert_eq!(
            ServiceKind::RabbitMq.supported_auth(),
            &[AuthKind::Credentials]
        );
        assert_eq!(
            ServiceKind::Minio.supported_auth(),
            &[AuthKind::Credentials]
        );
        assert_eq!(
            ServiceKind::MongoDb.supported_auth(),
            &[AuthKind::Credentials]
        );
    }

    #[test]
    fn secret_key_is_scoped_to_profile() {
        let id = Uuid::new_v4();
        let key = SecretKey::for_profile(id);
        assert_eq!(key.as_str(), format!("profile:{id}"));
    }

    #[test]
    fn auth_method_kind_and_secret_accessors() {
        let key = SecretKey::for_profile(Uuid::new_v4());

        assert_eq!(AuthMethod::WindowsAuth.kind(), AuthKind::WindowsAuth);
        assert!(AuthMethod::WindowsAuth.secret_key().is_none());

        let kubeconfig = AuthMethod::Kubeconfig {
            path: None,
            context: "minikube".to_string(),
        };
        assert_eq!(kubeconfig.kind(), AuthKind::Kubeconfig);
        assert!(kubeconfig.secret_key().is_none());

        let api_token = AuthMethod::ApiToken {
            username: Some("ci".to_string()),
            secret_key: key.clone(),
        };
        assert_eq!(api_token.kind(), AuthKind::ApiToken);
        assert_eq!(api_token.secret_key(), Some(&key));

        let credentials = credentials("app");
        assert_eq!(credentials.kind(), AuthKind::Credentials);
        assert!(credentials.secret_key().is_some());
    }

    #[test]
    fn auth_method_serializes_with_type_tag() {
        let key = SecretKey::for_profile(Uuid::nil());
        let auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: key.clone(),
        };
        let json = serde_json::to_value(&auth).unwrap();
        assert_eq!(json["type"], "credentials");
        assert_eq!(json["username"], "app");
        assert_eq!(json["secret_key"], key.as_str());

        let kube = AuthMethod::Kubeconfig {
            path: Some("/tmp/config".to_string()),
            context: "ctx".to_string(),
        };
        let json = serde_json::to_value(&kube).unwrap();
        assert_eq!(json["type"], "kubeconfig");
        assert_eq!(json["path"], "/tmp/config");
        assert_eq!(json["context"], "ctx");

        let windows: AuthMethod = serde_json::from_value(serde_json::json!({
            "type": "windows_auth"
        }))
        .unwrap();
        assert_eq!(windows, AuthMethod::WindowsAuth);
    }

    #[test]
    fn profile_json_roundtrip_and_tags_default() {
        let profile = postgres_profile();
        let json = serde_json::to_string(&profile).unwrap();
        let back: ConnectionProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(back, profile);

        let mut value = serde_json::to_value(&profile).unwrap();
        value.as_object_mut().unwrap().remove("tags");
        let without_tags: ConnectionProfile = serde_json::from_value(value).unwrap();
        assert!(without_tags.tags.is_empty());
    }

    #[test]
    fn validate_rejects_blank_name() {
        let mut profile = postgres_profile();
        profile.name = "   ".to_string();
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn validate_rejects_blank_host_for_network_services() {
        let mut profile = postgres_profile();
        profile.host = "  ".to_string();
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn validate_allows_kubeconfig_without_host() {
        let profile = ConnectionProfile::new(
            "cluster",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "minikube".to_string(),
            },
        );
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn validate_requires_kubeconfig_context() {
        let profile = ConnectionProfile::new(
            "cluster",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "   ".to_string(),
            },
        );
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn validate_rejects_unsupported_auth_for_kind() {
        let profile = ConnectionProfile::new(
            "k8s with password",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "https://rancher.internal",
            credentials("app"),
        );
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn validate_rejects_blank_username_for_non_redis() {
        let mut profile = postgres_profile();
        profile.auth = credentials("  ");
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn validate_allows_blank_username_for_redis() {
        let mut profile = ConnectionProfile::new(
            "cache",
            ServiceKind::Redis,
            Environment::Dev,
            "localhost",
            credentials(""),
        );
        assert!(profile.validate().is_ok());

        profile.auth = credentials("   ");
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn validate_allows_windows_auth_for_mssql() {
        let profile = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Test,
            "sql.internal",
            AuthMethod::WindowsAuth,
        );
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn validate_allows_api_token_without_username() {
        let profile = ConnectionProfile::new(
            "ci",
            ServiceKind::Jenkins,
            Environment::Dev,
            "https://jenkins.internal",
            AuthMethod::ApiToken {
                username: None,
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn tls_mode_defaults_to_prefer() {
        assert_eq!(TlsMode::default(), TlsMode::Prefer);
        assert_eq!(TlsMode::ALL.len(), 4);
        assert_eq!(TlsMode::ALL[0], TlsMode::Disable);
        assert_eq!(TlsMode::ALL[3], TlsMode::VerifyFull);

        assert_eq!(TlsMode::Disable.label(), "Disable");
        assert_eq!(TlsMode::Prefer.label(), "Prefer");
        assert_eq!(TlsMode::Require.label(), "Require");
        assert_eq!(TlsMode::VerifyFull.label(), "Verify Full");
        assert_eq!(TlsMode::VerifyFull.to_string(), "Verify Full");

        assert_eq!(postgres_profile().tls, TlsMode::Prefer);
    }

    #[test]
    fn tls_mode_serde_roundtrip() {
        assert_eq!(
            serde_json::to_string(&TlsMode::Disable).unwrap(),
            "\"disable\""
        );
        assert_eq!(
            serde_json::to_string(&TlsMode::Prefer).unwrap(),
            "\"prefer\""
        );
        assert_eq!(
            serde_json::to_string(&TlsMode::Require).unwrap(),
            "\"require\""
        );
        assert_eq!(
            serde_json::to_string(&TlsMode::VerifyFull).unwrap(),
            "\"verify_full\""
        );

        for mode in TlsMode::ALL {
            let json = serde_json::to_string(&mode).unwrap();
            let back: TlsMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, mode);
        }

        let profile = ConnectionProfile {
            tls: TlsMode::VerifyFull,
            ..postgres_profile()
        };
        let json = serde_json::to_string(&profile).unwrap();
        let back: ConnectionProfile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.tls, TlsMode::VerifyFull);
        assert_eq!(back, profile);
    }

    #[test]
    fn profile_without_tls_field_deserializes_as_prefer() {
        let profile = postgres_profile();
        let mut value = serde_json::to_value(&profile).unwrap();
        assert!(value.get("tls").is_some());
        value.as_object_mut().unwrap().remove("tls");

        let without_tls: ConnectionProfile = serde_json::from_value(value).unwrap();
        assert_eq!(without_tls.tls, TlsMode::Prefer);
    }

    #[test]
    fn connection_color_variants_roundtrip_as_snake_case() {
        let expected = [
            (ConnectionColor::Rose, "rose", "Rose"),
            (ConnectionColor::Amber, "amber", "Amber"),
            (ConnectionColor::Emerald, "emerald", "Emerald"),
            (ConnectionColor::Sky, "sky", "Sky"),
            (ConnectionColor::Violet, "violet", "Violet"),
            (ConnectionColor::Orange, "orange", "Orange"),
            (ConnectionColor::Teal, "teal", "Teal"),
        ];
        assert_eq!(ConnectionColor::ALL.len(), expected.len());

        for (color, wire, label) in expected {
            assert!(ConnectionColor::ALL.contains(&color));
            assert_eq!(color.label(), label);
            assert_eq!(
                serde_json::to_string(&color).unwrap(),
                format!("\"{wire}\"")
            );
            let back: ConnectionColor = serde_json::from_str(&format!("\"{wire}\"")).unwrap();
            assert_eq!(back, color);
        }
    }

    #[test]
    fn profile_without_color_field_deserializes_as_none() {
        let plain = postgres_profile();
        assert_eq!(plain.color, None);
        let plain_json = serde_json::to_value(&plain).unwrap();
        assert!(
            plain_json.get("color").is_none(),
            "None omits the field from serialized profiles"
        );

        let mut colored = postgres_profile();
        colored.color = Some(ConnectionColor::Teal);
        let mut legacy = serde_json::to_value(&colored).unwrap();
        assert_eq!(legacy["color"], serde_json::json!("teal"));
        legacy.as_object_mut().unwrap().remove("color");

        let without_color: ConnectionProfile = serde_json::from_value(legacy).unwrap();
        assert_eq!(without_color.color, None);

        let colored_back: ConnectionProfile =
            serde_json::from_value(serde_json::to_value(&colored).unwrap()).unwrap();
        assert_eq!(colored_back.color, Some(ConnectionColor::Teal));
    }

    #[test]
    fn tls_support_is_limited_to_database_kinds() {
        assert!(ServiceKind::Postgres.supports_tls_mode());
        assert!(ServiceKind::Mssql.supports_tls_mode());
        assert!(ServiceKind::MySql.supports_tls_mode());
        assert!(ServiceKind::MongoDb.supports_tls_mode());
        assert!(!ServiceKind::Kubernetes.supports_tls_mode());
        assert!(!ServiceKind::Redis.supports_tls_mode());
        assert!(!ServiceKind::RabbitMq.supports_tls_mode());
        assert!(!ServiceKind::Minio.supports_tls_mode());
        assert!(!ServiceKind::Jenkins.supports_tls_mode());
    }

    #[test]
    fn allows_empty_username_for_redis_and_mongodb_only() {
        for kind in ServiceKind::ALL {
            assert_eq!(
                kind.allows_empty_username(),
                matches!(kind, ServiceKind::Redis | ServiceKind::MongoDb),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn profile_without_visible_databases_deserializes_as_all_visible() {
        let profile = postgres_profile();
        let json = serde_json::to_value(&profile).unwrap();
        assert!(
            json.get("visible_databases").is_none(),
            "None omits the field from serialized profiles"
        );

        let mut legacy = json.clone();
        legacy.as_object_mut().unwrap().remove("visible_databases");
        let without_field: ConnectionProfile = serde_json::from_value(legacy).unwrap();
        assert_eq!(without_field.visible_databases, None);
    }

    #[test]
    fn visible_databases_serde_roundtrips() {
        let mut none = postgres_profile();
        none.visible_databases = Some(Vec::new());
        let empty_json = serde_json::to_value(&none).unwrap();
        assert_eq!(empty_json["visible_databases"], serde_json::json!([]));
        let empty_back: ConnectionProfile = serde_json::from_value(empty_json).unwrap();
        assert_eq!(empty_back.visible_databases, Some(Vec::new()));

        let mut listed = postgres_profile();
        listed.visible_databases = Some(vec!["a".to_string(), "b".to_string()]);
        let listed_json = serde_json::to_value(&listed).unwrap();
        assert_eq!(
            listed_json["visible_databases"],
            serde_json::json!(["a", "b"])
        );
        let listed_back: ConnectionProfile = serde_json::from_value(listed_json).unwrap();
        assert_eq!(
            listed_back.visible_databases,
            Some(vec!["a".to_string(), "b".to_string()])
        );
    }

    #[test]
    fn validate_rejects_tls_disable_for_kubernetes_api_token() {
        let mut profile = ConnectionProfile::new(
            "rancher",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "https://rancher.internal",
            AuthMethod::ApiToken {
                username: None,
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.tls = TlsMode::Disable;
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        for mode in [TlsMode::Prefer, TlsMode::Require, TlsMode::VerifyFull] {
            profile.tls = mode;
            assert!(profile.validate().is_ok(), "{mode:?} must be accepted");
        }
    }

    #[test]
    fn validate_allows_tls_disable_for_other_auth_and_kinds() {
        let mut kubeconfig = ConnectionProfile::new(
            "cluster",
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "minikube".to_string(),
            },
        );
        kubeconfig.tls = TlsMode::Disable;
        assert!(kubeconfig.validate().is_ok());

        let mut postgres = postgres_profile();
        postgres.tls = TlsMode::Disable;
        assert!(postgres.validate().is_ok());

        let mut mssql = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            "sql.internal",
            AuthMethod::WindowsAuth,
        );
        mssql.tls = TlsMode::Disable;
        assert!(mssql.validate().is_ok());
    }

    #[test]
    fn profile_without_auth_source_deserializes_as_none() {
        let profile = postgres_profile();
        let json = serde_json::to_value(&profile).unwrap();
        assert!(
            json.get("auth_source").is_none(),
            "None omits auth_source from serialized profiles"
        );
        let without_auth_source: ConnectionProfile = serde_json::from_value(json).unwrap();
        assert_eq!(without_auth_source.auth_source, None);

        let mut with_auth_source = postgres_profile();
        with_auth_source.auth_source = Some("admin".to_string());
        let json = serde_json::to_value(&with_auth_source).unwrap();
        assert_eq!(json["auth_source"], serde_json::json!("admin"));
        let back: ConnectionProfile = serde_json::from_value(json).unwrap();
        assert_eq!(back.auth_source.as_deref(), Some("admin"));
    }

    #[test]
    fn validate_allows_empty_username_for_mongodb() {
        let mut profile = ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            "localhost",
            credentials(""),
        );
        assert!(profile.validate().is_ok());

        profile.auth = credentials("   ");
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn validate_accepts_sanitized_mongodb_uris() {
        let mut profile = ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            "mongodb://h1:27017,h2/app?replicaSet=rs0",
            credentials("app"),
        );
        assert!(profile.validate().is_ok());

        profile.host = "mongodb+srv://cluster0.example.net/prod".to_string();
        assert!(profile.validate().is_ok());

        profile.host = "plain-host.example.net".to_string();
        assert!(profile.validate().is_ok());

        profile.host = "mongodb+srv://cluster0.example.net:27017/prod".to_string();
        let error = profile.validate().expect_err("invalid SRV URI must fail");
        assert!(matches!(error, CoreError::InvalidProfile(_)));

        profile.host = "mongodb://".to_string();
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn validate_rejects_mongodb_uri_with_userinfo_without_echoing_it() {
        let secret = "super-secret-password";
        let uri = format!("mongodb://app:{secret}@cluster0.example.net/prod?retryWrites=true");
        let profile = ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            uri.clone(),
            credentials("app"),
        );
        let error = profile.validate().expect_err("userinfo URI must fail");
        assert!(matches!(error, CoreError::InvalidProfile(_)));
        let message = error.to_string();
        assert!(!message.contains(secret), "{message}");
        assert!(!message.contains(&uri), "{message}");
        assert!(!message.contains("cluster0.example.net"), "{message}");
    }
}
