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
    /// Elasticsearch search engine.
    Elasticsearch,
    /// Snowflake cloud data warehouse.
    Snowflake,
}

impl ServiceKind {
    /// Every supported service kind.
    pub const ALL: [Self; 11] = [
        Self::Postgres,
        Self::Mssql,
        Self::MySql,
        Self::Kubernetes,
        Self::Redis,
        Self::RabbitMq,
        Self::Minio,
        Self::Jenkins,
        Self::MongoDb,
        Self::Elasticsearch,
        Self::Snowflake,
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
            Self::Elasticsearch => "Elasticsearch",
            Self::Snowflake => "Snowflake",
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
            Self::Elasticsearch => Some(9200),
            Self::Snowflake => Some(443),
        }
    }

    /// Whether profiles of this kind honor [`TlsMode`].
    ///
    /// The other services either speak plaintext by design (Redis, RabbitMQ, MinIO) or use their
    /// own transport (Kubernetes, Jenkins), so the field is ignored for them.
    pub fn supports_tls_mode(&self) -> bool {
        matches!(
            *self,
            Self::Postgres
                | Self::Mssql
                | Self::MySql
                | Self::MongoDb
                | Self::Elasticsearch
                | Self::Snowflake
        )
    }

    /// Whether this kind is browsed as collections of JSON documents.
    ///
    /// Document services use one session for every database and have no SQL console.
    pub fn is_document(self) -> bool {
        matches!(self, Self::MongoDb | Self::Elasticsearch)
    }

    /// Whether profiles of this kind can be reached through an SSH tunnel.
    ///
    /// These are the network database/cache protocols whose providers dial the host and port
    /// directly. Kubeconfig, HTTP API and URI-based providers are not tunneled this way.
    pub fn supports_ssh_tunnel(self) -> bool {
        matches!(
            self,
            Self::Postgres | Self::MySql | Self::Mssql | Self::Redis
        )
    }

    /// Whether a credentials profile may omit the username.
    ///
    /// Redis ACL users may be password-only, MongoDB supports unauthenticated connections and
    /// mechanisms where the username is optional, and Elasticsearch may run with security disabled,
    /// so all of them accept an empty username.
    pub fn allows_empty_username(self) -> bool {
        matches!(self, Self::Redis | Self::MongoDb | Self::Elasticsearch)
    }

    /// Whether a credentials profile may omit the password.
    ///
    /// Redis servers may run without `requirepass`, and MongoDB and Elasticsearch support
    /// unauthenticated connections when no username is supplied, so all of them allow an empty
    /// password.
    pub fn allows_empty_password(self) -> bool {
        matches!(self, Self::Redis | Self::MongoDb | Self::Elasticsearch)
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
            Self::Elasticsearch | Self::Snowflake => &[AuthKind::Credentials, AuthKind::ApiToken],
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

    /// Keyring entry name for the SSH login password of a profile's tunnel.
    pub fn for_ssh_password(profile_id: Uuid) -> Self {
        Self(format!("profile:{profile_id}:ssh-password"))
    }

    /// Keyring entry name for the private key passphrase of a profile's tunnel.
    pub fn for_ssh_passphrase(profile_id: Uuid) -> Self {
        Self(format!("profile:{profile_id}:ssh-passphrase"))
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

fn default_ssh_port() -> u16 {
    22
}

/// SSH bastion configuration used to reach a connection through a local port forward.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshTunnel {
    /// Host name or address of the SSH bastion.
    pub host: String,
    /// SSH port on the bastion.
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    /// User name used to authenticate to the bastion.
    pub username: String,
    /// Authentication method for the bastion.
    pub auth: SshAuth,
}

impl SshTunnel {
    /// Keyring entry holding this tunnel's secret, if its authentication method uses one.
    pub fn secret_key(&self) -> Option<&SecretKey> {
        self.auth.secret_key()
    }
}

/// How a profile authenticates against its SSH bastion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SshAuth {
    /// Password stored in the secret backend.
    Password {
        /// Keyring entry holding the password.
        secret_key: SecretKey,
    },
    /// OpenSSH private key on disk, optionally encrypted with a stored passphrase.
    PrivateKey {
        /// Path to the private key file.
        path: String,
        /// Optional keyring entry holding the passphrase.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passphrase_secret_key: Option<SecretKey>,
    },
    /// Delegate authentication to a running SSH agent.
    Agent,
}

impl SshAuth {
    /// Keyring entry holding the secret, if this method uses one.
    pub fn secret_key(&self) -> Option<&SecretKey> {
        match self {
            Self::Password { secret_key } => Some(secret_key),
            Self::PrivateKey {
                passphrase_secret_key: Some(secret_key),
                ..
            } => Some(secret_key),
            Self::PrivateKey { .. } | Self::Agent => None,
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
    /// Optional SSH bastion used to reach the service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshTunnel>,
    /// Local loopback address of the active SSH tunnel, filled in at connect time only.
    #[serde(skip)]
    pub dial_addr: Option<std::net::SocketAddr>,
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
            ssh: None,
            dial_addr: None,
        }
    }

    /// Every keyring entry that can hold a secret for this profile.
    ///
    /// Returns the primary service credential key first, followed by the SSH tunnel secret
    /// (password or private key passphrase) when one is configured.
    pub fn secret_keys(&self) -> Vec<&SecretKey> {
        let mut keys = Vec::new();
        if let Some(key) = self.auth.secret_key() {
            keys.push(key);
        }
        if let Some(ssh) = &self.ssh
            && let Some(key) = ssh.secret_key()
        {
            keys.push(key);
        }
        keys
    }

    /// Host and port the provider should dial before any SSH tunnel rewrites the address.
    ///
    /// Understands plain host names, bare and bracketed IPv6 literals (`[::1]`, `[::1]:5432`) and
    /// Redis URLs (`redis://host:6379/0`, `rediss://host`). An explicit port embedded in the host
    /// takes precedence over [`ConnectionProfile::port`], which in turn falls back to the service
    /// kind's default port.
    pub fn network_target(&self) -> CoreResult<(String, u16)> {
        let raw = self.host.trim();
        if raw.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must not be empty".to_string(),
            ));
        }

        let authority = strip_redis_scheme(raw);
        if authority.contains("://") {
            return Err(CoreError::InvalidProfile(
                "host must not contain a URL scheme".to_string(),
            ));
        }
        let authority = authority.split('/').next().unwrap_or("");
        if authority.contains('@') {
            return Err(CoreError::InvalidProfile(
                "host must not embed credentials; use the username/password fields".to_string(),
            ));
        }

        let (host, explicit_port) = split_network_host_port(authority)?;
        let host = host.trim();
        let host = if self.kind == ServiceKind::Mssql {
            host.split_once('\\')
                .map(|(host, _instance)| host.trim())
                .unwrap_or(host)
        } else {
            host
        };
        if host.is_empty() {
            return Err(CoreError::InvalidProfile(
                "host must include a host name".to_string(),
            ));
        }

        let port = match explicit_port {
            Some(port) => port,
            None => self
                .port
                .or_else(|| self.kind.default_port())
                .ok_or_else(|| {
                    CoreError::InvalidProfile(format!(
                        "{} does not have a default network port",
                        self.kind.label()
                    ))
                })?,
        };
        if port == 0 {
            return Err(CoreError::InvalidProfile(
                "port must be greater than zero".to_string(),
            ));
        }

        Ok((host.to_string(), port))
    }

    /// Local SSH tunnel address the provider must dial, if any.
    ///
    /// This is fail-closed: a profile with SSH enabled is an error until the tunnel layer assigns
    /// a loopback address, so a provider can never silently bypass the tunnel and dial the remote
    /// host directly.
    pub fn dial_target(&self) -> CoreResult<Option<std::net::SocketAddr>> {
        match (&self.ssh, self.dial_addr) {
            (Some(_), Some(addr)) => Ok(Some(addr)),
            (Some(_), None) => Err(CoreError::InvalidProfile(
                "SSH tunnel dial address is missing; connect through the SSH tunnel factory"
                    .to_string(),
            )),
            (None, _) => Ok(None),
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

        if self.kind == ServiceKind::Elasticsearch && self.host.contains(['@', '?', '#']) {
            return Err(CoreError::InvalidProfile(
                "Elasticsearch URLs must not contain `@`, `?` or `#`; enter credentials in the \
                 credential fields instead"
                    .to_string(),
            ));
        }

        if self.kind == ServiceKind::Snowflake {
            let host = self.host.trim().to_ascii_lowercase();
            if host.contains(['@', '?', '#']) {
                return Err(CoreError::InvalidProfile(
                    "Snowflake hosts must not contain `@`, `?` or `#`; enter credentials in the \
                     credential fields instead"
                        .to_string(),
                ));
            }
            if host.contains("://") && !host.starts_with("https://") {
                return Err(CoreError::InvalidProfile(
                    "Snowflake connections require HTTPS".to_string(),
                ));
            }
            if self.tls == TlsMode::Disable {
                return Err(CoreError::InvalidProfile(
                    "Snowflake connections require TLS".to_string(),
                ));
            }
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

        if let Some(ssh) = &self.ssh {
            self.validate_ssh(ssh)?;
        }

        Ok(())
    }

    fn validate_ssh(&self, ssh: &SshTunnel) -> CoreResult<()> {
        if !self.kind.supports_ssh_tunnel() {
            return Err(CoreError::InvalidProfile(format!(
                "{} does not support SSH tunnels",
                self.kind.label()
            )));
        }
        if ssh.host.trim().is_empty() {
            return Err(CoreError::InvalidProfile(
                "SSH host must not be empty".to_string(),
            ));
        }
        if ssh.username.trim().is_empty() {
            return Err(CoreError::InvalidProfile(
                "SSH username must not be empty".to_string(),
            ));
        }
        if ssh.port == 0 {
            return Err(CoreError::InvalidProfile(
                "SSH port must be greater than zero".to_string(),
            ));
        }
        if let SshAuth::PrivateKey { path, .. } = &ssh.auth
            && path.trim().is_empty()
        {
            return Err(CoreError::InvalidProfile(
                "SSH private key path must not be empty".to_string(),
            ));
        }
        if self.kind == ServiceKind::Postgres && self.host.trim().starts_with('/') {
            return Err(CoreError::InvalidProfile(
                "PostgreSQL Unix socket hosts cannot be used through an SSH tunnel".to_string(),
            ));
        }
        if self.kind == ServiceKind::Mssql {
            let has_instance = self
                .host
                .split_once('\\')
                .is_some_and(|(_, instance)| !instance.trim().is_empty());
            if has_instance && matches!(self.port, None | Some(1433)) {
                return Err(CoreError::InvalidProfile(
                    "MSSQL named instances use the SQL Browser service over UDP, which cannot be \
                     forwarded through an SSH tunnel; enter an explicit non-1433 TCP port"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Combines the profile's stored flag with an ad-hoc UI request.
    pub fn effective_read_only(&self, requested: bool) -> bool {
        self.read_only || requested
    }
}

fn strip_redis_scheme(raw: &str) -> &str {
    if raw
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("rediss://"))
    {
        &raw[9..]
    } else if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("redis://"))
    {
        &raw[8..]
    } else {
        raw
    }
}

fn split_network_host_port(authority: &str) -> CoreResult<(&str, Option<u16>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(closing) = rest.find(']') else {
            return Err(CoreError::InvalidProfile(
                "invalid IPv6 host: missing closing ']'".to_string(),
            ));
        };
        let host = &rest[..closing];
        let after = &rest[closing + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(port) = after.strip_prefix(':') {
            if port.is_empty() {
                return Err(CoreError::InvalidProfile(
                    "port must not be empty".to_string(),
                ));
            }
            Some(
                port.parse::<u16>()
                    .map_err(|_| CoreError::InvalidProfile(format!("invalid port `{port}`")))?,
            )
        } else {
            return Err(CoreError::InvalidProfile(
                "invalid characters after IPv6 host".to_string(),
            ));
        };
        return Ok((host, port));
    }

    if authority.matches(':').count() > 1 {
        // A bare IPv6 literal (`::1`) must not be mistaken for `host:port`.
        return Ok((authority, None));
    }

    match authority.split_once(':') {
        Some((host, port)) => {
            if port.is_empty() {
                return Err(CoreError::InvalidProfile(
                    "port must not be empty".to_string(),
                ));
            }
            let port = port
                .parse::<u16>()
                .map_err(|_| CoreError::InvalidProfile(format!("invalid port `{port}`")))?;
            Ok((host, Some(port)))
        }
        None => Ok((authority, None)),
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
        assert_eq!(ServiceKind::ALL.len(), 11);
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
        assert_eq!(ServiceKind::Elasticsearch.default_port(), Some(9200));
        assert_eq!(
            ServiceKind::Elasticsearch.supported_auth(),
            &[AuthKind::Credentials, AuthKind::ApiToken]
        );
        assert_eq!(ServiceKind::Snowflake.default_port(), Some(443));
        assert_eq!(ServiceKind::Snowflake.label(), "Snowflake");
        assert_eq!(
            ServiceKind::Snowflake.supported_auth(),
            &[AuthKind::Credentials, AuthKind::ApiToken]
        );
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
    fn snowflake_profiles_require_https_and_a_nonempty_username() {
        let make = |host: &str| {
            ConnectionProfile::new(
                "warehouse",
                ServiceKind::Snowflake,
                Environment::Dev,
                host,
                AuthMethod::Credentials {
                    username: "KESTREL".to_string(),
                    secret_key: SecretKey::for_profile(Uuid::nil()),
                },
            )
        };
        assert!(make("myorg-myaccount").validate().is_ok());
        assert!(
            make("https://myorg-myaccount.snowflakecomputing.com")
                .validate()
                .is_ok()
        );
        assert!(
            make("http://myorg-myaccount.snowflakecomputing.com")
                .validate()
                .is_err()
        );
        assert!(
            make("user@myorg-myaccount.snowflakecomputing.com")
                .validate()
                .is_err()
        );
        let mut no_tls = make("myorg-myaccount");
        no_tls.tls = TlsMode::Disable;
        assert!(no_tls.validate().is_err());
        let mut no_user = make("myorg-myaccount");
        no_user.auth = AuthMethod::Credentials {
            username: String::new(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        };
        assert!(no_user.validate().is_err());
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
        assert!(ServiceKind::Elasticsearch.supports_tls_mode());
        assert!(!ServiceKind::Kubernetes.supports_tls_mode());
        assert!(!ServiceKind::Redis.supports_tls_mode());
        assert!(!ServiceKind::RabbitMq.supports_tls_mode());
        assert!(!ServiceKind::Minio.supports_tls_mode());
        assert!(!ServiceKind::Jenkins.supports_tls_mode());
    }

    #[test]
    fn allows_empty_username_for_kinds_that_can_run_without_sign_in() {
        for kind in ServiceKind::ALL {
            assert_eq!(
                kind.allows_empty_username(),
                matches!(
                    kind,
                    ServiceKind::Redis | ServiceKind::MongoDb | ServiceKind::Elasticsearch
                ),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn allows_empty_password_for_kinds_that_can_run_without_sign_in() {
        for kind in ServiceKind::ALL {
            assert_eq!(
                kind.allows_empty_password(),
                matches!(
                    kind,
                    ServiceKind::Redis | ServiceKind::MongoDb | ServiceKind::Elasticsearch
                ),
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

    fn ssh_password_for(profile_id: Uuid) -> SshTunnel {
        SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "tunnel".to_string(),
            auth: SshAuth::Password {
                secret_key: SecretKey::for_ssh_password(profile_id),
            },
        }
    }

    fn profile_with_ssh(mut profile: ConnectionProfile) -> ConnectionProfile {
        profile.ssh = Some(ssh_password_for(profile.id));
        profile
    }

    #[test]
    fn ssh_secret_key_names_are_scoped_to_profile() {
        let id = Uuid::new_v4();
        assert_eq!(
            SecretKey::for_ssh_password(id).as_str(),
            format!("profile:{id}:ssh-password")
        );
        assert_eq!(
            SecretKey::for_ssh_passphrase(id).as_str(),
            format!("profile:{id}:ssh-passphrase")
        );
    }

    #[test]
    fn profile_without_ssh_field_deserializes_as_none() {
        let profile = postgres_profile();
        let json = serde_json::to_value(&profile).unwrap();
        assert!(json.get("ssh").is_none());
        assert!(json.get("dial_addr").is_none());

        let mut legacy = json.clone();
        legacy.as_object_mut().unwrap().remove("ssh");
        let without_ssh: ConnectionProfile = serde_json::from_value(legacy).unwrap();
        assert_eq!(without_ssh.ssh, None);
        assert_eq!(without_ssh.dial_addr, None);
    }

    #[test]
    fn ssh_tunnel_serde_roundtrips_all_auth_variants() {
        let id = Uuid::new_v4();
        let mut profile = postgres_profile();
        profile.id = id;

        let password = SshTunnel {
            host: "bastion.internal".to_string(),
            port: 2222,
            username: "tunnel".to_string(),
            auth: SshAuth::Password {
                secret_key: SecretKey::for_ssh_password(id),
            },
        };
        profile.ssh = Some(password.clone());
        let json = serde_json::to_value(&profile).unwrap();
        assert_eq!(json["ssh"]["host"], "bastion.internal");
        assert_eq!(json["ssh"]["port"], 2222);
        assert_eq!(json["ssh"]["auth"]["type"], "password");
        assert!(json.get("dial_addr").is_none());
        let back: ConnectionProfile = serde_json::from_value(json).unwrap();
        assert_eq!(back.ssh.as_ref(), Some(&password));

        let private_key = SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "tunnel".to_string(),
            auth: SshAuth::PrivateKey {
                path: "~/.ssh/id_ed25519".to_string(),
                passphrase_secret_key: Some(SecretKey::for_ssh_passphrase(id)),
            },
        };
        profile.ssh = Some(private_key.clone());
        let json = serde_json::to_value(&profile).unwrap();
        assert_eq!(json["ssh"]["auth"]["type"], "private_key");
        assert_eq!(json["ssh"]["auth"]["path"], "~/.ssh/id_ed25519");
        assert_eq!(
            json["ssh"]["auth"]["passphrase_secret_key"],
            SecretKey::for_ssh_passphrase(id).as_str()
        );
        let back: ConnectionProfile = serde_json::from_value(json).unwrap();
        assert_eq!(back.ssh.as_ref(), Some(&private_key));

        let no_passphrase = SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "tunnel".to_string(),
            auth: SshAuth::PrivateKey {
                path: "/keys/id_rsa".to_string(),
                passphrase_secret_key: None,
            },
        };
        profile.ssh = Some(no_passphrase.clone());
        let json = serde_json::to_value(&profile).unwrap();
        assert!(
            json["ssh"]["auth"]
                .as_object()
                .unwrap()
                .get("passphrase_secret_key")
                .is_none()
        );
        let back: ConnectionProfile = serde_json::from_value(json).unwrap();
        assert_eq!(back.ssh.as_ref(), Some(&no_passphrase));

        let agent = SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "tunnel".to_string(),
            auth: SshAuth::Agent,
        };
        profile.ssh = Some(agent.clone());
        let json = serde_json::to_value(&profile).unwrap();
        assert_eq!(json["ssh"]["auth"]["type"], "agent");
        let back: ConnectionProfile = serde_json::from_value(json).unwrap();
        assert_eq!(back.ssh.as_ref(), Some(&agent));
    }

    #[test]
    fn ssh_port_defaults_to_22_when_missing_from_json() {
        let tunnel: SshTunnel = serde_json::from_value(serde_json::json!({
            "host": "bastion.internal",
            "username": "tunnel",
            "auth": { "type": "agent" }
        }))
        .unwrap();
        assert_eq!(tunnel.port, 22);
    }

    #[test]
    fn secret_keys_include_primary_and_ssh_secrets() {
        let profile = postgres_profile();
        let primary = profile.auth.secret_key().unwrap().clone();
        assert_eq!(profile.secret_keys(), vec![&primary]);

        let mut password_profile = profile.clone();
        let ssh_key = SecretKey::for_ssh_password(profile.id);
        password_profile.ssh = Some(SshTunnel {
            host: "bastion.internal".into(),
            port: 22,
            username: "tunnel".into(),
            auth: SshAuth::Password {
                secret_key: ssh_key.clone(),
            },
        });
        assert_eq!(password_profile.secret_keys(), vec![&primary, &ssh_key]);

        let passphrase_key = SecretKey::for_ssh_passphrase(profile.id);
        let mut key_profile = profile.clone();
        key_profile.ssh = Some(SshTunnel {
            host: "bastion.internal".into(),
            port: 22,
            username: "tunnel".into(),
            auth: SshAuth::PrivateKey {
                path: "/tmp/id_ed25519".into(),
                passphrase_secret_key: Some(passphrase_key.clone()),
            },
        });
        assert_eq!(key_profile.secret_keys(), vec![&primary, &passphrase_key]);

        let mut agent_profile = profile;
        agent_profile.ssh = Some(SshTunnel {
            host: "bastion.internal".into(),
            port: 22,
            username: "tunnel".into(),
            auth: SshAuth::Agent,
        });
        assert_eq!(agent_profile.secret_keys(), vec![&primary]);
    }

    #[test]
    fn ssh_tunnel_is_supported_only_for_database_and_redis_kinds() {
        for kind in ServiceKind::ALL {
            assert_eq!(
                kind.supports_ssh_tunnel(),
                matches!(
                    kind,
                    ServiceKind::Postgres
                        | ServiceKind::MySql
                        | ServiceKind::Mssql
                        | ServiceKind::Redis
                ),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn validate_accepts_only_scheme_host_and_path_in_an_elasticsearch_url() {
        let mut profile = ConnectionProfile::new(
            "search",
            ServiceKind::Elasticsearch,
            Environment::Dev,
            "https://search.internal/path",
            credentials("elastic"),
        );
        assert!(profile.validate().is_ok());

        for host in [
            "https://elastic:hunter2@search.internal",
            "https://search.internal/?api_key=hunter2",
            "https://search.internal/orders/_doc#hunter2",
        ] {
            profile.host = host.to_string();
            let message = profile.validate().unwrap_err().to_string();
            assert!(!message.contains("hunter2"), "{message}");
        }
    }

    #[test]
    fn validate_accepts_valid_ssh_tunnel() {
        let profile = profile_with_ssh(postgres_profile());
        assert!(profile.validate().is_ok());

        let redis = profile_with_ssh(ConnectionProfile::new(
            "cache",
            ServiceKind::Redis,
            Environment::Dev,
            "redis.internal",
            credentials(""),
        ));
        assert!(redis.validate().is_ok());
    }

    #[test]
    fn validate_rejects_ssh_tunnel_on_unsupported_kinds() {
        let mongo = ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            "mongo.internal",
            credentials("app"),
        );
        let error = profile_with_ssh(mongo).validate().unwrap_err();
        assert!(matches!(error, CoreError::InvalidProfile(_)));

        let jenkins = ConnectionProfile::new(
            "ci",
            ServiceKind::Jenkins,
            Environment::Dev,
            "jenkins.internal",
            AuthMethod::ApiToken {
                username: None,
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        let error = profile_with_ssh(jenkins).validate().unwrap_err();
        assert!(matches!(error, CoreError::InvalidProfile(_)));
    }

    #[test]
    fn validate_rejects_invalid_ssh_fields() {
        let mut profile = profile_with_ssh(postgres_profile());
        profile.ssh.as_mut().unwrap().host = "   ".to_string();
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        let mut profile = profile_with_ssh(postgres_profile());
        profile.ssh.as_mut().unwrap().username = "  ".to_string();
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        let mut profile = profile_with_ssh(postgres_profile());
        profile.ssh.as_mut().unwrap().port = 0;
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        let mut profile = profile_with_ssh(postgres_profile());
        profile.ssh.as_mut().unwrap().auth = SshAuth::PrivateKey {
            path: "   ".to_string(),
            passphrase_secret_key: None,
        };
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        let mut profile = profile_with_ssh(postgres_profile());
        profile.ssh.as_mut().unwrap().auth = SshAuth::PrivateKey {
            path: " ~/.ssh/id_ed25519 ".to_string(),
            passphrase_secret_key: None,
        };
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn validate_rejects_postgres_unix_socket_through_ssh() {
        let mut profile = profile_with_ssh(postgres_profile());
        profile.host = "/var/run/postgresql".to_string();
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        profile.ssh = None;
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn validate_rejects_mssql_named_instance_without_explicit_nonstandard_port() {
        let mssql = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            r"sql.internal\SQLEXPRESS",
            credentials("sa"),
        );
        let profile = profile_with_ssh(mssql.clone());
        assert_eq!(profile.port, Some(1433));
        assert!(matches!(
            profile.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        let mut no_port = profile_with_ssh(mssql);
        no_port.port = None;
        assert!(matches!(
            no_port.validate(),
            Err(CoreError::InvalidProfile(_))
        ));

        let mut explicit = no_port.clone();
        explicit.port = Some(1434);
        assert!(explicit.validate().is_ok());

        let plain = profile_with_ssh(ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            "sql.internal",
            credentials("sa"),
        ));
        assert!(plain.validate().is_ok());
    }

    #[test]
    fn mssql_network_target_strips_named_instance_suffix() {
        let mut profile = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            r"sql.internal\SQLEXPRESS",
            credentials("sa"),
        );
        profile.port = Some(1434);
        assert_eq!(
            profile.network_target().unwrap(),
            ("sql.internal".to_string(), 1434)
        );
    }

    #[test]
    fn network_target_parses_hosts_urls_and_defaults() {
        let mut profile = postgres_profile();
        assert_eq!(
            profile.network_target().unwrap(),
            ("localhost".to_string(), 5432)
        );

        profile.host = "db.internal:6543".to_string();
        assert_eq!(
            profile.network_target().unwrap(),
            ("db.internal".to_string(), 6543)
        );

        profile.host = "[::1]".to_string();
        profile.port = None;
        assert_eq!(profile.network_target().unwrap(), ("::1".to_string(), 5432));

        profile.host = "[::1]:6544".to_string();
        assert_eq!(profile.network_target().unwrap(), ("::1".to_string(), 6544));

        profile.host = "::1".to_string();
        assert_eq!(profile.network_target().unwrap(), ("::1".to_string(), 5432));

        let mut redis = ConnectionProfile::new(
            "cache",
            ServiceKind::Redis,
            Environment::Dev,
            "redis://redis.internal",
            credentials(""),
        );
        assert_eq!(
            redis.network_target().unwrap(),
            ("redis.internal".to_string(), 6379)
        );

        redis.host = "redis://redis.internal:6380/2".to_string();
        assert_eq!(
            redis.network_target().unwrap(),
            ("redis.internal".to_string(), 6380)
        );

        redis.host = "rediss://redis.internal:6390/0".to_string();
        assert_eq!(
            redis.network_target().unwrap(),
            ("redis.internal".to_string(), 6390)
        );

        redis.host = "redis://redis.internal".to_string();
        redis.port = Some(7000);
        assert_eq!(
            redis.network_target().unwrap(),
            ("redis.internal".to_string(), 7000)
        );

        redis.host = "redis://[::1]:6381/1".to_string();
        assert_eq!(redis.network_target().unwrap(), ("::1".to_string(), 6381));

        redis.host = "  ".to_string();
        assert!(matches!(
            redis.network_target(),
            Err(CoreError::InvalidProfile(_))
        ));

        redis.host = "redis.internal:not-a-port".to_string();
        assert!(matches!(
            redis.network_target(),
            Err(CoreError::InvalidProfile(_))
        ));

        redis.host = "redis://user:pass@redis.internal".to_string();
        assert!(matches!(
            redis.network_target(),
            Err(CoreError::InvalidProfile(_))
        ));
    }

    #[test]
    fn dial_target_is_fail_closed_for_ssh_profiles() {
        let mut profile = postgres_profile();
        assert_eq!(profile.dial_target().unwrap(), None);

        let addr: std::net::SocketAddr = "127.0.0.1:41234".parse().unwrap();
        profile.dial_addr = Some(addr);
        assert_eq!(profile.dial_target().unwrap(), None);

        let mut ssh_profile = postgres_profile();
        ssh_profile.ssh = Some(ssh_password_for(ssh_profile.id));
        assert!(matches!(
            ssh_profile.dial_target(),
            Err(CoreError::InvalidProfile(_))
        ));

        ssh_profile.dial_addr = Some(addr);
        assert_eq!(ssh_profile.dial_target().unwrap(), Some(addr));
    }
}
