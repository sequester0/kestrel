//! Add/edit connection dialog.
//!
//! The form *logic* lives in [`ConnectionFormData`], which has no window or entity dependency so
//! it can be unit-tested headlessly. The view below only binds those fields to GPUI widgets.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogClose, DialogId};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, Theme, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::mongo_uri;
use kestrel_core::{
    AuthKind, AuthMethod, ConnectionColor, ConnectionProfile, CoreError, Environment, KafkaAuth,
    KafkaSettings, OverlaySecretStore, ProfileField, ProfileSecretChanges, ProviderRegistry,
    SecretChange, SecretKey, SecretStore, ServiceKind, SshAuth, SshHostKey, SshTunnel, TlsMode,
};
use uuid::Uuid;

use crate::connection_color;
use crate::env_style;
use crate::icons::{Lucide, service_brand_icon};
use crate::runtime;
use crate::state::ProfilesModel;

/// Field a validation error belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormField {
    /// Display name.
    Name,
    /// Host or URL.
    Host,
    /// Network port.
    Port,
    /// Username used by credentials or token authentication.
    Username,
    /// Password or token.
    Secret,
    /// Kubeconfig context.
    KubeContext,
    /// Production write confirmation checkbox.
    Confirmation,
    /// SSH bastion host.
    SshHost,
    /// SSH bastion port.
    SshPort,
    /// SSH bastion username.
    SshUsername,
    /// SSH password.
    SshSecret,
    /// SSH private key path.
    SshKeyPath,
    /// A cross-field problem reported by [`ConnectionProfile::validate`].
    Profile,
}

/// One validation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// Field that failed validation.
    pub field: FormField,
    /// Human readable explanation.
    pub message: String,
}

impl FieldError {
    fn new(field: FormField, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Whether an empty password is valid for `kind` with the given username.
///
/// Redis may run without authentication and MongoDB connects unauthenticated when no username is
/// supplied, so both allow an empty password only while the username field is empty. A non-empty
/// username (a Redis ACL user or a MongoDB user) always requires a password.
fn password_is_optional_for(kind: ServiceKind, username: &str) -> bool {
    kind.allows_empty_password() && username.trim().is_empty()
}

/// Whether token sign-in of `kind` has no use for a username.
fn hides_token_username(kind: ServiceKind) -> bool {
    kind == ServiceKind::Elasticsearch
}

/// Whether the keyring entry referenced by an edited profile is known to exist.
///
/// The secret value itself is never stored in the form; this state only distinguishes an
/// unchecked key from a confirmed present or missing entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StoredSecretState {
    /// Not probed yet. Treated like [`Self::Present`] until the lookup completes.
    #[default]
    Unknown,
    /// The secret store returned a value (or the lookup failed, so assume it exists).
    Present,
    /// The secret store confirmed that no entry exists for the profile's secret key.
    Absent,
}

/// Authentication method for an SSH bastion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SshAuthKind {
    /// Password stored in the secret backend.
    #[default]
    Password,
    /// OpenSSH private key on disk, optionally protected by a passphrase.
    PrivateKey,
    /// Delegate authentication to a running SSH agent.
    Agent,
}

impl SshAuthKind {
    /// All selectable SSH authentication methods.
    pub const ALL: [Self; 3] = [Self::Password, Self::PrivateKey, Self::Agent];

    /// Human-readable label shown in the form.
    pub fn label(self) -> &'static str {
        match self {
            Self::Password => "Password",
            Self::PrivateKey => "Private Key",
            Self::Agent => "SSH Agent",
        }
    }
}

/// Pure, window-independent state of the add/edit form.
#[derive(Clone)]
pub struct ConnectionFormData {
    pub kafka: KafkaSettings,
    /// Profile id. Preserved in edit mode and pre-generated in add mode.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Service kind.
    pub kind: ServiceKind,
    /// Deployment environment.
    pub environment: Environment,
    /// Host or URL.
    pub host: String,
    /// Port as typed by the user; empty means "service default".
    pub port: String,
    /// Optional database for SQL and document services.
    pub database: String,
    /// Optional MongoDB authentication database (`authSource`).
    pub auth_source: String,
    /// Selected authentication method.
    pub auth_kind: AuthKind,
    /// Username for credentials/token authentication.
    pub username: String,
    /// New secret. Always empty in edit mode so the keyring value is never read back.
    pub secret: String,
    /// Optional kubeconfig path.
    pub kubeconfig_path: String,
    /// Kubeconfig context.
    pub kube_context: String,
    /// Whether write operations are blocked.
    pub read_only: bool,
    /// TLS enforcement mode, preserved across edits.
    pub tls: TlsMode,
    /// The user's choice outside of production, remembered across environment switches.
    pub read_only_user_override: Option<bool>,
    /// Explicit acknowledgement required for writable production profiles.
    pub write_confirmation: bool,
    /// Whether this form edits an existing profile.
    pub is_edit: bool,
    /// Keyring key of the existing secret, kept when no new secret is typed.
    pub existing_secret_key: Option<SecretKey>,
    /// Sign-in method that `existing_secret_key` was saved for.
    pub existing_auth_kind: Option<AuthKind>,
    /// Whether the keyring entry behind `existing_secret_key` is present, absent or not checked.
    pub stored_secret_state: StoredSecretState,
    /// Whether the user asked to delete the stored secret when saving this profile.
    pub clear_stored_secret: bool,
    /// Free-form tags preserved from the edited profile.
    pub tags: Vec<String>,
    /// Explorer database visibility preserved from the edited profile.
    pub visible_databases: Option<Vec<String>>,
    /// Optional accent color chosen for the connection.
    pub color: Option<ConnectionColor>,
    /// Whether the connection should be reached through an SSH tunnel.
    pub ssh_enabled: bool,
    /// SSH bastion host name or address.
    pub ssh_host: String,
    /// SSH bastion port as typed by the user.
    pub ssh_port: String,
    /// SSH bastion username.
    pub ssh_username: String,
    /// Selected SSH authentication method.
    pub ssh_auth_kind: SshAuthKind,
    /// New SSH password. Always empty in edit mode.
    pub ssh_password: String,
    /// Whether the keyring entry behind `existing_ssh_password_key` is present or absent.
    pub ssh_password_state: StoredSecretState,
    /// Keyring key of an existing SSH password, kept when no new password is typed.
    pub existing_ssh_password_key: Option<SecretKey>,
    /// Path to the SSH private key file.
    pub ssh_key_path: String,
    /// New SSH private key passphrase. Always empty in edit mode.
    pub ssh_passphrase: String,
    /// Whether the keyring entry behind `existing_ssh_passphrase_key` is present or absent.
    pub ssh_passphrase_state: StoredSecretState,
    /// Keyring key of an existing SSH private key passphrase.
    pub existing_ssh_passphrase_key: Option<SecretKey>,
    /// Whether the user asked to delete the stored SSH passphrase when saving.
    pub clear_stored_ssh_passphrase: bool,
}

impl fmt::Debug for ConnectionFormData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = |value: &str| {
            if value.is_empty() { "" } else { "[REDACTED]" }
        };
        f.debug_struct("ConnectionFormData")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("environment", &self.environment)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("kafka", &self.kafka)
            .field("database", &self.database)
            .field("auth_source", &self.auth_source)
            .field("auth_kind", &self.auth_kind)
            .field("username", &self.username)
            .field("secret", &redacted(&self.secret))
            .field("kubeconfig_path", &self.kubeconfig_path)
            .field("kube_context", &self.kube_context)
            .field("read_only", &self.read_only)
            .field("tls", &self.tls)
            .field("read_only_user_override", &self.read_only_user_override)
            .field("write_confirmation", &self.write_confirmation)
            .field("is_edit", &self.is_edit)
            .field("existing_secret_key", &self.existing_secret_key)
            .field("existing_auth_kind", &self.existing_auth_kind)
            .field("stored_secret_state", &self.stored_secret_state)
            .field("clear_stored_secret", &self.clear_stored_secret)
            .field("tags", &self.tags)
            .field("visible_databases", &self.visible_databases)
            .field("color", &self.color)
            .field("ssh_enabled", &self.ssh_enabled)
            .field("ssh_host", &self.ssh_host)
            .field("ssh_port", &self.ssh_port)
            .field("ssh_username", &self.ssh_username)
            .field("ssh_auth_kind", &self.ssh_auth_kind)
            .field("ssh_password", &redacted(&self.ssh_password))
            .field("ssh_password_state", &self.ssh_password_state)
            .field("existing_ssh_password_key", &self.existing_ssh_password_key)
            .field("ssh_key_path", &self.ssh_key_path)
            .field("ssh_passphrase", &redacted(&self.ssh_passphrase))
            .field("ssh_passphrase_state", &self.ssh_passphrase_state)
            .field(
                "existing_ssh_passphrase_key",
                &self.existing_ssh_passphrase_key,
            )
            .field(
                "clear_stored_ssh_passphrase",
                &self.clear_stored_ssh_passphrase,
            )
            .finish()
    }
}

impl Default for ConnectionFormData {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionFormData {
    /// Blank form for a new development connection.
    pub fn new() -> Self {
        let kind = ServiceKind::Postgres;
        Self {
            id: Uuid::new_v4(),
            name: String::new(),
            kind,
            environment: Environment::Dev,
            host: String::new(),
            port: kind
                .default_port()
                .map(|port| port.to_string())
                .unwrap_or_default(),
            database: String::new(),
            auth_source: String::new(),
            kafka: KafkaSettings::default(),
            auth_kind: AuthKind::Credentials,
            username: String::new(),
            secret: String::new(),
            kubeconfig_path: String::new(),
            kube_context: String::new(),
            read_only: Environment::Dev.default_read_only(),
            tls: TlsMode::Prefer,
            read_only_user_override: Some(Environment::Dev.default_read_only()),
            write_confirmation: false,
            is_edit: false,
            existing_secret_key: None,
            existing_auth_kind: None,
            stored_secret_state: StoredSecretState::Unknown,
            clear_stored_secret: false,
            tags: Vec::new(),
            visible_databases: None,
            color: None,
            ssh_enabled: false,
            ssh_host: String::new(),
            ssh_port: "22".to_string(),
            ssh_username: String::new(),
            ssh_auth_kind: SshAuthKind::Password,
            ssh_password: String::new(),
            ssh_password_state: StoredSecretState::Unknown,
            existing_ssh_password_key: None,
            ssh_key_path: String::new(),
            ssh_passphrase: String::new(),
            ssh_passphrase_state: StoredSecretState::Unknown,
            existing_ssh_passphrase_key: None,
            clear_stored_ssh_passphrase: false,
        }
    }

    /// Blank form pre-selected for `kind`, with its default port and compatible authentication.
    pub fn for_kind(kind: ServiceKind) -> Self {
        let mut form = Self::new();
        form.set_kind(kind);
        form
    }

    /// Form pre-filled from an existing profile. The secret input is intentionally left empty.
    pub fn from_profile(profile: &ConnectionProfile) -> Self {
        let (username, kubeconfig_path, kube_context) = match &profile.auth {
            AuthMethod::Kafka { settings } => {
                (settings.username.clone(), String::new(), String::new())
            }
            AuthMethod::WindowsAuth => (String::new(), String::new(), String::new()),
            AuthMethod::Kubeconfig { path, context } => (
                String::new(),
                path.clone().unwrap_or_default(),
                context.clone(),
            ),
            AuthMethod::ApiToken { username, .. } => (
                username.clone().unwrap_or_default(),
                String::new(),
                String::new(),
            ),
            AuthMethod::Credentials { username, .. } => {
                (username.clone(), String::new(), String::new())
            }
        };

        let (
            ssh_enabled,
            ssh_host,
            ssh_port,
            ssh_username,
            ssh_auth_kind,
            ssh_key_path,
            existing_ssh_password_key,
            existing_ssh_passphrase_key,
        ) = match &profile.ssh {
            Some(ssh) => {
                let (auth_kind, key_path, password_key, passphrase_key) = match &ssh.auth {
                    SshAuth::Password { secret_key } => (
                        SshAuthKind::Password,
                        String::new(),
                        Some(secret_key.clone()),
                        None,
                    ),
                    SshAuth::PrivateKey {
                        path,
                        passphrase_secret_key,
                    } => (
                        SshAuthKind::PrivateKey,
                        path.clone(),
                        None,
                        passphrase_secret_key.clone(),
                    ),
                    SshAuth::Agent => (SshAuthKind::Agent, String::new(), None, None),
                };
                (
                    true,
                    ssh.host.clone(),
                    ssh.port.to_string(),
                    ssh.username.clone(),
                    auth_kind,
                    key_path,
                    password_key,
                    passphrase_key,
                )
            }
            None => (
                false,
                String::new(),
                "22".to_string(),
                String::new(),
                SshAuthKind::Password,
                String::new(),
                None,
                None,
            ),
        };

        Self {
            id: profile.id,
            name: profile.name.clone(),
            kind: profile.kind,
            environment: profile.environment,
            host: profile.host.clone(),
            port: profile
                .port
                .map(|port| port.to_string())
                .unwrap_or_default(),
            database: profile.database.clone().unwrap_or_default(),
            auth_source: profile.auth_source.clone().unwrap_or_default(),
            kafka: match &profile.auth {
                AuthMethod::Kafka { settings } => (**settings).clone(),
                _ => KafkaSettings::default(),
            },
            auth_kind: profile.auth.kind(),
            username,
            secret: String::new(),
            kubeconfig_path,
            kube_context,
            read_only: profile.read_only,
            tls: profile.tls,
            read_only_user_override: if profile.environment == Environment::Prod {
                None
            } else {
                Some(profile.read_only)
            },
            write_confirmation: false,
            is_edit: true,
            existing_secret_key: profile.auth.secret_key().cloned(),
            existing_auth_kind: Some(profile.auth.kind()),
            stored_secret_state: StoredSecretState::Unknown,
            clear_stored_secret: false,
            tags: profile.tags.clone(),
            visible_databases: profile.visible_databases.clone(),
            color: profile.color,
            ssh_enabled,
            ssh_host,
            ssh_port,
            ssh_username,
            ssh_auth_kind,
            ssh_password: String::new(),
            ssh_password_state: StoredSecretState::Unknown,
            existing_ssh_password_key,
            ssh_key_path,
            ssh_passphrase: String::new(),
            ssh_passphrase_state: StoredSecretState::Unknown,
            existing_ssh_passphrase_key,
            clear_stored_ssh_passphrase: false,
        }
    }

    /// Switches the service kind.
    ///
    /// The port follows the new service's default while the user has not customised it, and an
    /// authentication method the new kind cannot use is replaced by the first supported one.
    pub fn set_kind(&mut self, kind: ServiceKind) {
        if self.kind == kind {
            return;
        }

        let previous_default = self.kind.default_port().map(|port| port.to_string());
        let port_untouched =
            self.port.trim().is_empty() || Some(self.port.trim().to_string()) == previous_default;

        if kind == ServiceKind::Kafka {
            self.tls = TlsMode::VerifyFull;
            self.read_only = true;
        }
        self.kind = kind;
        // A database whitelist belongs to one service kind; switching kinds invalidates it.
        self.visible_databases = None;
        if !kind.allows_empty_password() {
            self.clear_stored_secret = false;
        }
        if port_untouched {
            self.port = kind
                .default_port()
                .map(|port| port.to_string())
                .unwrap_or_default();
        }

        if !kind.supported_auth().contains(&self.auth_kind) {
            self.auth_kind = kind
                .supported_auth()
                .first()
                .copied()
                .unwrap_or(AuthKind::Credentials);
        }
    }

    /// Switches the environment and applies the production read-only safety rule.
    pub fn set_environment(&mut self, environment: Environment) {
        if self.environment == environment {
            return;
        }

        let entering_prod = environment == Environment::Prod;
        let leaving_prod = self.environment == Environment::Prod;

        if entering_prod && !leaving_prod {
            self.read_only_user_override = Some(self.read_only);
            self.read_only = true;
        } else if leaving_prod && !entering_prod {
            self.read_only = self.read_only_user_override.unwrap_or(false);
        }

        if self.kind == ServiceKind::Kafka {
            self.read_only = true;
        }
        self.environment = environment;
        self.write_confirmation = false;
    }

    /// Sets the read-only flag and remembers it as the user's preference outside production.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
        if self.environment != Environment::Prod {
            self.read_only_user_override = Some(read_only);
        }
        self.write_confirmation = false;
    }

    /// Whether saving this form requires the production write confirmation.
    pub fn needs_write_confirmation(&self) -> bool {
        env_style::requires_write_confirmation(self.environment, self.read_only)
    }

    /// Whether the password/token field may be left empty for the selected service.
    pub fn password_is_optional(&self) -> bool {
        self.auth_kind == AuthKind::Credentials
            && password_is_optional_for(self.kind, &self.username)
    }

    /// Whether the edited profile has a keyring entry that saving can keep.
    ///
    /// Unknown keys are treated as present until the edit dialog's background probe confirms
    /// that the entry is missing. A password cannot serve as an API key or the other way around, so
    /// an entry saved for another sign-in method does not count.
    pub fn has_stored_secret(&self) -> bool {
        self.existing_secret_key.is_some()
            && self.stored_secret_state != StoredSecretState::Absent
            && !self.changes_secret_type()
    }

    /// Whether the edited profile switches between two sign-in methods that both store a secret.
    fn changes_secret_type(&self) -> bool {
        self.existing_secret_key.is_some()
            && matches!(self.auth_kind, AuthKind::Credentials | AuthKind::ApiToken)
            && self.existing_auth_kind != Some(self.auth_kind)
    }

    /// Placeholder for the password/token input, reflecting whether a stored secret can be kept.
    pub fn secret_placeholder(&self) -> &'static str {
        if self.has_stored_secret() {
            "•••• (unchanged)"
        } else if self.password_is_optional() {
            "Optional password"
        } else {
            "Password or token"
        }
    }

    /// Updates the typed secret and drops a pending clear request once a replacement is typed.
    pub fn set_secret(&mut self, secret: impl Into<String>) {
        self.secret = secret.into();
        if !self.secret.is_empty() {
            self.clear_stored_secret = false;
        }
    }

    /// Whether saving this form must delete the profile's existing stored secret.
    ///
    /// Clearing only applies to kinds that allow a missing password, only to an existing stored
    /// secret, and only when no replacement password was typed.
    pub fn clears_stored_secret(&self) -> bool {
        self.clear_stored_secret
            && self.kind.allows_empty_password()
            && self.has_stored_secret()
            && self.secret.is_empty()
    }

    /// Switches the SSH authentication method, dropping a pending clear-passphrase request.
    pub fn set_ssh_auth_kind(&mut self, auth_kind: SshAuthKind) {
        if self.ssh_auth_kind == auth_kind {
            return;
        }
        self.ssh_auth_kind = auth_kind;
        self.clear_stored_ssh_passphrase = false;
    }

    /// Whether the edited profile has an SSH password keyring entry that saving can keep.
    pub fn has_stored_ssh_password(&self) -> bool {
        self.existing_ssh_password_key.is_some()
            && self.ssh_password_state != StoredSecretState::Absent
    }

    /// Placeholder for the SSH password input.
    pub fn ssh_password_placeholder(&self) -> &'static str {
        if self.has_stored_ssh_password() {
            "•••• (unchanged)"
        } else {
            "Password"
        }
    }

    /// Updates the typed SSH password.
    pub fn set_ssh_password(&mut self, password: impl Into<String>) {
        self.ssh_password = password.into();
    }

    /// Whether the edited profile has an SSH passphrase keyring entry that saving can keep.
    pub fn has_stored_ssh_passphrase(&self) -> bool {
        self.existing_ssh_passphrase_key.is_some()
            && self.ssh_passphrase_state != StoredSecretState::Absent
    }

    /// Placeholder for the SSH private key passphrase input.
    pub fn ssh_passphrase_placeholder(&self) -> &'static str {
        if self.has_stored_ssh_passphrase() {
            "•••• (unchanged)"
        } else {
            "Passphrase (optional)"
        }
    }

    /// Updates the typed SSH passphrase and unchecks a pending "clear stored passphrase" request.
    pub fn set_ssh_passphrase(&mut self, passphrase: impl Into<String>) {
        self.ssh_passphrase = passphrase.into();
        if !self.ssh_passphrase.is_empty() {
            self.clear_stored_ssh_passphrase = false;
        }
    }

    /// Whether saving this form must delete a stored SSH passphrase.
    pub fn clears_stored_ssh_passphrase(&self) -> bool {
        self.clear_stored_ssh_passphrase
            && self.ssh_auth_kind == SshAuthKind::PrivateKey
            && self.has_stored_ssh_passphrase()
            && self.ssh_passphrase.is_empty()
    }

    /// Validates the form and builds the profile plus the optional new secret.
    ///
    /// An empty secret in edit mode is reported as `None`, which keeps the existing keyring entry
    /// untouched unless [`Self::clears_stored_secret`] is true. The returned profile has never had
    /// a secret read into it.
    pub fn to_profile(&self) -> Result<(ConnectionProfile, Option<String>), Vec<FieldError>> {
        let (profile, changes) = self.to_profile_with_secret_changes()?;
        let secret = match changes.primary {
            SecretChange::Set(secret) => Some(secret),
            SecretChange::Keep | SecretChange::Clear => None,
        };
        Ok((profile, secret))
    }

    /// Validates the form and builds the profile plus secret changes for the primary credential
    /// and the SSH tunnel credential.
    pub fn to_profile_with_secret_changes(
        &self,
    ) -> Result<(ConnectionProfile, ProfileSecretChanges), Vec<FieldError>> {
        let mut errors = Vec::new();

        let name = self.name.trim();
        if name.is_empty() {
            errors.push(FieldError::new(FormField::Name, "Name is required."));
        }

        let uses_kubeconfig = self.auth_kind == AuthKind::Kubeconfig;
        let host = self.host.trim();
        if !uses_kubeconfig && host.is_empty() {
            errors.push(FieldError::new(FormField::Host, "Host is required."));
        }

        let port = if self.kind == ServiceKind::MongoDb && mongo_uri::is_mongo_uri(host) {
            None
        } else {
            match self.port.trim() {
                "" => self.kind.default_port(),
                raw => match raw.parse::<u16>() {
                    Ok(port) if port > 0 => Some(port),
                    _ => {
                        errors.push(FieldError::new(
                            FormField::Port,
                            "Port must be a number between 1 and 65535.",
                        ));
                        self.kind.default_port()
                    }
                },
            }
        };

        let username = self.username.trim();
        if self.auth_kind == AuthKind::Credentials
            && username.is_empty()
            && !self.kind.allows_empty_username()
        {
            errors.push(FieldError::new(
                FormField::Username,
                "Username is required.",
            ));
        }
        if self.auth_kind == AuthKind::Kubeconfig && self.kube_context.trim().is_empty() {
            errors.push(FieldError::new(
                FormField::KubeContext,
                "A kubeconfig context is required.",
            ));
        }

        let uses_secret = matches!(self.auth_kind, AuthKind::Credentials | AuthKind::ApiToken)
            || self.auth_kind == AuthKind::Kafka && self.kafka.mechanism.needs_secret();
        if cfg!(windows)
            && self.kind == ServiceKind::Kafka
            && uses_secret
            && self.secret.encode_utf16().count() > 1280
        {
            errors.push(FieldError::new(FormField::Secret, "This credential exceeds the Windows credential limit. For long bearer tokens, select OAuth token file."));
        }
        let clears_stored_secret = self.clears_stored_secret();
        let has_secret =
            !self.secret.is_empty() || (self.has_stored_secret() && !clears_stored_secret);
        // Redis servers may run without authentication and MongoDB connects unauthenticated when
        // no username is entered, so an empty password is accepted for those cases only while no
        // username is set. A stored secret may only satisfy the requirement if this profile
        // already had one and the form does not ask to clear it. An edit form whose profile used
        // Windows authentication or kubeconfig has no secret to fall back to, so switching it to
        // a secret-backed method requires typing one.
        let password_optional = self.password_is_optional();
        if uses_secret && !has_secret && !password_optional {
            errors.push(FieldError::new(
                FormField::Secret,
                "A password or token is required.",
            ));
        }

        if self.needs_write_confirmation() && !self.write_confirmation {
            errors.push(FieldError::new(
                FormField::Confirmation,
                "Confirm that writes affect production before saving.",
            ));
        }

        let ssh_requested = self.ssh_enabled && self.kind.supports_ssh_tunnel();
        let mut ssh_config: Option<(String, u16, String)> = None;
        if ssh_requested {
            let ssh_host = self.ssh_host.trim();
            if ssh_host.is_empty() {
                errors.push(FieldError::new(FormField::SshHost, "SSH host is required."));
            }

            let ssh_port = match self.ssh_port.trim().parse::<u16>() {
                Ok(port) if port >= 1 => port,
                _ => {
                    errors.push(FieldError::new(
                        FormField::SshPort,
                        "SSH port must be a number between 1 and 65535.",
                    ));
                    0
                }
            };

            let ssh_username = self.ssh_username.trim();
            if ssh_username.is_empty() {
                errors.push(FieldError::new(
                    FormField::SshUsername,
                    "SSH username is required.",
                ));
            }

            match self.ssh_auth_kind {
                SshAuthKind::Password => {
                    if self.ssh_password.is_empty() && !self.has_stored_ssh_password() {
                        errors.push(FieldError::new(
                            FormField::SshSecret,
                            "SSH password is required.",
                        ));
                    }
                }
                SshAuthKind::PrivateKey => {
                    if self.ssh_key_path.trim().is_empty() {
                        errors.push(FieldError::new(
                            FormField::SshKeyPath,
                            "SSH private key path is required.",
                        ));
                    }
                }
                SshAuthKind::Agent => {}
            }

            if self.kind == ServiceKind::Postgres && host.starts_with('/') {
                errors.push(FieldError::new(
                    FormField::Host,
                    "PostgreSQL Unix socket hosts cannot be used through an SSH tunnel.",
                ));
            }
            if self.kind == ServiceKind::Mssql {
                let has_instance = host
                    .split_once('\\')
                    .is_some_and(|(_, instance)| !instance.trim().is_empty());
                if has_instance && matches!(port, None | Some(1433)) {
                    errors.push(FieldError::new(
                        FormField::Host,
                        "MSSQL named instances use the SQL Browser service over UDP, which \
                         cannot be forwarded through an SSH tunnel; enter an explicit non-1433 \
                         TCP port",
                    ));
                }
            }

            if !ssh_host.is_empty() && ssh_port >= 1 && !ssh_username.is_empty() {
                ssh_config = Some((ssh_host.to_string(), ssh_port, ssh_username.to_string()));
            }
        }

        if !errors.is_empty() {
            return Err(errors);
        }

        let secret_key = self
            .existing_secret_key
            .clone()
            .unwrap_or_else(|| SecretKey::for_profile(self.id));

        let auth = match self.auth_kind {
            AuthKind::Kafka => {
                let mut settings = self.kafka.clone();
                settings.username = if settings.mechanism.needs_username() {
                    username.into()
                } else {
                    String::new()
                };
                settings.secret = uses_secret.then_some(secret_key);
                if settings.mechanism != KafkaAuth::ClientCredentials {
                    settings.token_endpoint.clear();
                    settings.scope.clear();
                }
                if settings.mechanism != KafkaAuth::BearerFile {
                    settings.bearer_path.clear();
                }
                AuthMethod::Kafka {
                    settings: Box::new(settings),
                }
            }
            AuthKind::WindowsAuth => AuthMethod::WindowsAuth,
            AuthKind::Kubeconfig => AuthMethod::Kubeconfig {
                path: non_empty(&self.kubeconfig_path),
                context: self.kube_context.trim().to_string(),
            },
            AuthKind::ApiToken => AuthMethod::ApiToken {
                username: non_empty(username).filter(|_| !hides_token_username(self.kind)),
                secret_key,
            },
            AuthKind::Credentials => AuthMethod::Credentials {
                username: username.to_string(),
                secret_key,
            },
        };

        let database = match self.kind {
            // SQL and document services store the database to open on.
            ServiceKind::Postgres
            | ServiceKind::Mssql
            | ServiceKind::MySql
            | ServiceKind::MongoDb => non_empty(&self.database),
            // Kubernetes reuses the field as the default namespace.
            ServiceKind::Kubernetes => non_empty(&self.database),
            _ => None,
        };
        let auth_source = match self.kind {
            ServiceKind::MongoDb => non_empty(&self.auth_source),
            _ => None,
        };

        let ssh = ssh_config.map(|(host, port, username)| {
            let auth = match self.ssh_auth_kind {
                SshAuthKind::Password => SshAuth::Password {
                    secret_key: self
                        .existing_ssh_password_key
                        .clone()
                        .unwrap_or_else(|| SecretKey::for_ssh_password(self.id)),
                },
                SshAuthKind::PrivateKey => {
                    let passphrase_secret_key = if !self.ssh_passphrase.is_empty() {
                        Some(
                            self.existing_ssh_passphrase_key
                                .clone()
                                .unwrap_or_else(|| SecretKey::for_ssh_passphrase(self.id)),
                        )
                    } else if self.has_stored_ssh_passphrase() && !self.clear_stored_ssh_passphrase
                    {
                        self.existing_ssh_passphrase_key.clone()
                    } else {
                        None
                    };
                    SshAuth::PrivateKey {
                        path: self.ssh_key_path.trim().to_string(),
                        passphrase_secret_key,
                    }
                }
                SshAuthKind::Agent => SshAuth::Agent,
            };
            SshTunnel {
                host,
                port,
                username,
                auth,
            }
        });

        let profile = ConnectionProfile {
            id: self.id,
            name: name.to_string(),
            kind: self.kind,
            environment: self.environment,
            read_only: self.kind == ServiceKind::Kafka || self.read_only,
            host: host.to_string(),
            port,
            database,
            auth_source,
            auth,
            tls: self.tls,
            tags: self.tags.clone(),
            visible_databases: self.visible_databases.clone(),
            color: self.color,
            ssh,
            dial_addr: None,
        };

        if let Err(err) = profile.validate() {
            // The form shows no message for `Profile`, and only the host of an Elasticsearch
            // profile can still be invalid here.
            let field = match self.kind {
                ServiceKind::Elasticsearch => FormField::Host,
                _ => FormField::Profile,
            };
            return Err(vec![FieldError::new(field, err.to_string())]);
        }

        let primary = if uses_secret && !self.secret.is_empty() {
            SecretChange::Set(self.secret.clone())
        } else if clears_stored_secret || self.changes_secret_type() {
            SecretChange::Clear
        } else {
            SecretChange::Keep
        };

        let has_previous_ssh_secret =
            self.existing_ssh_password_key.is_some() || self.existing_ssh_passphrase_key.is_some();
        let ssh_change = match &profile.ssh {
            Some(tunnel) => match &tunnel.auth {
                SshAuth::Password { .. } => {
                    if !self.ssh_password.is_empty() {
                        SecretChange::Set(self.ssh_password.clone())
                    } else {
                        SecretChange::Keep
                    }
                }
                SshAuth::PrivateKey {
                    passphrase_secret_key,
                    ..
                } => {
                    if !self.ssh_passphrase.is_empty() {
                        SecretChange::Set(self.ssh_passphrase.clone())
                    } else if self.clears_stored_ssh_passphrase()
                        || (passphrase_secret_key.is_none() && has_previous_ssh_secret)
                    {
                        SecretChange::Clear
                    } else {
                        SecretChange::Keep
                    }
                }
                SshAuth::Agent => {
                    if has_previous_ssh_secret {
                        SecretChange::Clear
                    } else {
                        SecretChange::Keep
                    }
                }
            },
            None => {
                if has_previous_ssh_secret {
                    SecretChange::Clear
                } else {
                    SecretChange::Keep
                }
            }
        };

        Ok((
            profile,
            ProfileSecretChanges {
                primary,
                ssh: ssh_change,
            },
        ))
    }
}

/// Builds the secret store used by `Test Connection`, overlaying unsaved primary and SSH secrets
/// (and hiding pending clears) on top of the persisted secret backend.
fn test_secret_store(
    base: Arc<dyn SecretStore>,
    profile: &ConnectionProfile,
    changes: &ProfileSecretChanges,
) -> Arc<dyn SecretStore> {
    let mut overrides: Vec<(SecretKey, Option<String>)> = Vec::new();
    if let Some(key) = profile.auth.secret_key().cloned() {
        match &changes.primary {
            SecretChange::Set(secret) => overrides.push((key, Some(secret.clone()))),
            SecretChange::Clear => overrides.push((key, None)),
            SecretChange::Keep => {}
        }
    }
    if let Some(key) = profile
        .ssh
        .as_ref()
        .and_then(|ssh| ssh.secret_key())
        .cloned()
    {
        match &changes.ssh {
            SecretChange::Set(secret) => overrides.push((key, Some(secret.clone()))),
            SecretChange::Clear => overrides.push((key, None)),
            SecretChange::Keep => {}
        }
    }
    if overrides.is_empty() {
        return base;
    }
    let mut store = OverlaySecretStore::new(base);
    for (key, value) in overrides {
        store = match value {
            Some(secret) => store.and_secret(key, secret),
            None => store.and_hidden(key),
        };
    }
    Arc::new(store)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum TestState {
    #[default]
    Idle,
    Testing,
    Passed(String),
    Failed(String),
    HostKeyUnknown(Box<SshHostKey>),
}

struct KafkaInputs {
    ca_path: Entity<InputState>,
    certificate_path: Entity<InputState>,
    client_key_path: Entity<InputState>,
    bearer_path: Entity<InputState>,
    token_endpoint: Entity<InputState>,
    scope: Entity<InputState>,
}

impl KafkaInputs {
    fn new(
        settings: &KafkaSettings,
        window: &mut Window,
        cx: &mut Context<ConnectionDialogView>,
    ) -> Self {
        let mut input =
            |value: &str| cx.new(|cx| InputState::new(window, cx).default_value(value.to_owned()));
        Self {
            ca_path: input(&settings.ca_path),
            certificate_path: input(&settings.certificate_path),
            client_key_path: input(&settings.client_key_path),
            bearer_path: input(&settings.bearer_path),
            token_endpoint: input(&settings.token_endpoint),
            scope: input(&settings.scope),
        }
    }

    fn fields(&self) -> impl Iterator<Item = Entity<InputState>> {
        [
            self.ca_path.clone(),
            self.certificate_path.clone(),
            self.client_key_path.clone(),
            self.bearer_path.clone(),
            self.token_endpoint.clone(),
            self.scope.clone(),
        ]
        .into_iter()
    }

    fn sync(&self, settings: &mut KafkaSettings, cx: &App) {
        settings.ca_path = self.ca_path.read(cx).value().trim().to_owned();
        settings.certificate_path = self.certificate_path.read(cx).value().trim().to_owned();
        settings.client_key_path = self.client_key_path.read(cx).value().trim().to_owned();
        settings.bearer_path = self.bearer_path.read(cx).value().trim().to_owned();
        settings.token_endpoint = self.token_endpoint.read(cx).value().trim().to_owned();
        settings.scope = self.scope.read(cx).value().trim().to_owned();
    }
}

impl ConnectionDialogView {
    fn kafka_fields(&self, cx: &mut Context<Self>) -> AnyElement {
        let mechanism = self.form.kafka.mechanism;
        let inputs = &self.inputs.kafka;
        let mut fields = v_flex().gap_2().w_full();
        let field = |label: &'static str, input: &Entity<InputState>| {
            labeled(label, Input::new(input).w_full(), None, cx)
        };
        if mechanism.needs_username() {
            fields = fields.child(field(
                if mechanism == KafkaAuth::ClientCredentials {
                    "Client ID"
                } else {
                    "Username"
                },
                &self.inputs.username,
            ));
        }
        if mechanism.needs_secret() {
            fields = fields.child(labeled(
                match mechanism {
                    KafkaAuth::ClientCredentials => "Client secret",
                    KafkaAuth::Bearer => "Bearer token",
                    _ => "Password",
                },
                Input::new(&self.inputs.secret).w_full(),
                self.error_for(FormField::Secret),
                cx,
            ));
        }
        match mechanism {
            KafkaAuth::ClientCredentials => {
                fields = fields
                    .child(field("HTTPS token endpoint", &inputs.token_endpoint))
                    .child(field("Scope (optional)", &inputs.scope));
            }
            KafkaAuth::BearerFile => {
                fields = fields.child(field("Bearer token file path", &inputs.bearer_path));
            }
            _ => {}
        }
        if self.form.tls == TlsMode::VerifyFull {
            fields = fields
                .child(field("CA certificate PEM path (optional)", &inputs.ca_path))
                .child(field(
                    "Client certificate PEM path (optional)",
                    &inputs.certificate_path,
                ))
                .child(field(
                    "Client private key PEM path (optional)",
                    &inputs.client_key_path,
                ));
        }
        fields.into_any_element()
    }
}

struct ConnectionInputs {
    kafka: KafkaInputs,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
    auth_source: Entity<InputState>,
    username: Entity<InputState>,
    secret: Entity<InputState>,
    kubeconfig_path: Entity<InputState>,
    kube_context: Entity<InputState>,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_username: Entity<InputState>,
    ssh_password: Entity<InputState>,
    ssh_key_path: Entity<InputState>,
    ssh_passphrase: Entity<InputState>,
}

impl ConnectionInputs {
    fn new(
        form: &ConnectionFormData,
        window: &mut Window,
        cx: &mut Context<ConnectionDialogView>,
    ) -> Self {
        let secret_placeholder = form.secret_placeholder();
        let host_placeholder = if form.kind == ServiceKind::MongoDb {
            "hostname or mongodb+srv://…"
        } else {
            "Host or URL"
        };
        let ssh_password_placeholder = form.ssh_password_placeholder();
        let ssh_passphrase_placeholder = form.ssh_passphrase_placeholder();

        Self {
            kafka: KafkaInputs::new(&form.kafka, window, cx),
            name: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Connection name")
                    .default_value(form.name.clone())
            }),
            host: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(host_placeholder)
                    .default_value(form.host.clone())
            }),
            port: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Default")
                    .default_value(form.port.clone())
            }),
            database: cx.new(|cx| {
                let placeholder = if form.kind == ServiceKind::Kubernetes {
                    "Default namespace (optional)"
                } else {
                    "Optional database"
                };
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(form.database.clone())
            }),
            auth_source: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("admin")
                    .default_value(form.auth_source.clone())
            }),
            username: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Username")
                    .default_value(form.username.clone())
            }),
            secret: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(secret_placeholder)
                    .masked(true)
            }),
            kubeconfig_path: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("~/.kube/config (optional)")
                    .default_value(form.kubeconfig_path.clone())
            }),
            kube_context: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Context name")
                    .default_value(form.kube_context.clone())
            }),
            ssh_host: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Bastion host")
                    .default_value(form.ssh_host.clone())
            }),
            ssh_port: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("22")
                    .default_value(form.ssh_port.clone())
            }),
            ssh_username: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("SSH username")
                    .default_value(form.ssh_username.clone())
            }),
            ssh_password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(ssh_password_placeholder)
                    .masked(true)
            }),
            ssh_key_path: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("~/.ssh/id_ed25519")
                    .default_value(form.ssh_key_path.clone())
            }),
            ssh_passphrase: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(ssh_passphrase_placeholder)
                    .masked(true)
            }),
        }
    }
}

/// Debounce before reading a typed kubeconfig path, so every keystroke does not hit the disk.
const KUBE_CONTEXT_DEBOUNCE: Duration = Duration::from_millis(200);

/// Dialog view for adding or editing a connection.
pub struct ConnectionDialogView {
    form: ConnectionFormData,
    profiles: Entity<ProfilesModel>,
    providers: Arc<ProviderRegistry>,
    secrets: Arc<dyn SecretStore>,
    inputs: ConnectionInputs,
    /// Context names discovered from the selected kubeconfig.
    kube_contexts: Vec<String>,
    /// Monotonic counter that discards suggestions resolved for an older kubeconfig path.
    suggestions_gen: u64,
    /// Pending debounce and off-thread context lookup; dropping it cancels the previous request.
    suggestions_task: Option<Task<()>>,
    errors: Vec<FieldError>,
    save_error: Option<String>,
    saving: bool,
    test_state: TestState,
    /// Monotonic counter that discards test results started before an edit or newer test.
    test_generation: u64,
    dialog_id: Option<DialogId>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ConnectionDialogView {
    /// Builds the dialog view for a new connection, or for `profile` in edit mode.
    pub fn new(
        profile: Option<ConnectionProfile>,
        initial_kind: Option<ServiceKind>,
        profiles: Entity<ProfilesModel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = match &profile {
            Some(profile) => ConnectionFormData::from_profile(profile),
            None => initial_kind
                .map(ConnectionFormData::for_kind)
                .unwrap_or_default(),
        };
        let (providers, secrets) = {
            let services = crate::state::AppServices::global(cx);
            (services.providers.clone(), services.secrets.clone())
        };
        let inputs = ConnectionInputs::new(&form, window, cx);

        let mut this = Self {
            form,
            profiles,
            providers,
            secrets,
            inputs,
            kube_contexts: Vec::new(),
            suggestions_gen: 0,
            suggestions_task: None,
            errors: Vec::new(),
            save_error: None,
            saving: false,
            test_state: TestState::Idle,
            test_generation: 0,
            dialog_id: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: Vec::new(),
        };
        // Typing a new kubeconfig path must repopulate the context suggestions without closing
        // and reopening the dialog.
        this._subscriptions.push(cx.subscribe(
            &this.inputs.kubeconfig_path,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_kube_contexts(cx);
                    this.invalidate_test_state(cx);
                }
            },
        ));
        let field_inputs = [
            (this.inputs.name.clone(), FormField::Name),
            (this.inputs.host.clone(), FormField::Host),
            (this.inputs.port.clone(), FormField::Port),
            (this.inputs.database.clone(), FormField::Profile),
            (this.inputs.auth_source.clone(), FormField::Profile),
            (this.inputs.username.clone(), FormField::Username),
            (this.inputs.secret.clone(), FormField::Secret),
            (this.inputs.kube_context.clone(), FormField::KubeContext),
            (this.inputs.ssh_host.clone(), FormField::SshHost),
            (this.inputs.ssh_port.clone(), FormField::SshPort),
            (this.inputs.ssh_username.clone(), FormField::SshUsername),
            (this.inputs.ssh_password.clone(), FormField::SshSecret),
            (this.inputs.ssh_key_path.clone(), FormField::SshKeyPath),
        ];
        for (input, field) in field_inputs.into_iter().chain(
            this.inputs
                .kafka
                .fields()
                .map(|input| (input, FormField::Profile)),
        ) {
            this._subscriptions.push(cx.subscribe(
                &input,
                move |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.clear_field_error(field, cx);
                        if field != FormField::Name {
                            this.invalidate_test_state(cx);
                        }
                    }
                },
            ));
        }
        this._subscriptions.push(cx.subscribe_in(
            &this.inputs.host,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.maybe_split_mongo_userinfo(window, cx);
                    cx.notify();
                }
            },
        ));
        // Keep the password label in sync with the optionality rules for usernames.
        this._subscriptions.push(cx.subscribe(
            &this.inputs.username,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.form.username = this.inputs.username.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        // Typing a replacement password supersedes a pending "clear stored password" request.
        this._subscriptions.push(cx.subscribe(
            &this.inputs.secret,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let secret = this.inputs.secret.read(cx).value().to_string();
                    this.form.set_secret(secret);
                    cx.notify();
                }
            },
        ));
        this._subscriptions.push(cx.subscribe(
            &this.inputs.ssh_host,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.form.ssh_host = this.inputs.ssh_host.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        this._subscriptions.push(cx.subscribe(
            &this.inputs.ssh_port,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.form.ssh_port = this.inputs.ssh_port.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        this._subscriptions.push(cx.subscribe(
            &this.inputs.ssh_username,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.form.ssh_username = this.inputs.ssh_username.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        this._subscriptions.push(cx.subscribe(
            &this.inputs.ssh_password,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let password = this.inputs.ssh_password.read(cx).value().to_string();
                    this.form.set_ssh_password(password);
                    cx.notify();
                }
            },
        ));
        this._subscriptions.push(cx.subscribe(
            &this.inputs.ssh_key_path,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.form.ssh_key_path = this.inputs.ssh_key_path.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        this._subscriptions.push(cx.subscribe(
            &this.inputs.ssh_passphrase,
            |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let passphrase = this.inputs.ssh_passphrase.read(cx).value().to_string();
                    this.form.set_ssh_passphrase(passphrase);
                    this.invalidate_test_state(cx);
                    cx.notify();
                }
            },
        ));
        // A profile saved without a password still records its secret key, so probe the keyring
        // off the UI thread to tell "kept password" apart from "no stored secret". Only the
        // presence state is returned; the secret value is dropped on the background executor.
        if let Some(key) = this.form.existing_secret_key.clone() {
            let secrets = this.secrets.clone();
            let secret_input = this.inputs.secret.clone();
            let window_handle = window.window_handle();
            let probe = cx.background_executor().spawn(async move {
                match secrets.get(&key) {
                    Ok(Some(_)) | Err(_) => StoredSecretState::Present,
                    Ok(None) => StoredSecretState::Absent,
                }
            });
            cx.spawn(async move |this, cx| {
                let state = probe.await;
                let placeholder = this.update(cx, |this, cx| {
                    this.form.stored_secret_state = state;
                    if state == StoredSecretState::Absent {
                        this.form.clear_stored_secret = false;
                    }
                    cx.notify();
                    this.form.secret_placeholder()
                });
                if let Ok(placeholder) = placeholder {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        secret_input.update(cx, |input, cx| {
                            input.set_placeholder(placeholder, window, cx);
                        });
                    });
                }
            })
            .detach();
        }
        if let Some(key) = this.form.existing_ssh_password_key.clone() {
            let secrets = this.secrets.clone();
            let ssh_password_input = this.inputs.ssh_password.clone();
            let window_handle = window.window_handle();
            let probe = cx.background_executor().spawn(async move {
                match secrets.get(&key) {
                    Ok(Some(_)) | Err(_) => StoredSecretState::Present,
                    Ok(None) => StoredSecretState::Absent,
                }
            });
            cx.spawn(async move |this, cx| {
                let state = probe.await;
                let placeholder = this.update(cx, |this, cx| {
                    this.form.ssh_password_state = state;
                    cx.notify();
                    this.form.ssh_password_placeholder()
                });
                if let Ok(placeholder) = placeholder {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        ssh_password_input.update(cx, |input, cx| {
                            input.set_placeholder(placeholder, window, cx);
                        });
                    });
                }
            })
            .detach();
        }
        if let Some(key) = this.form.existing_ssh_passphrase_key.clone() {
            let secrets = this.secrets.clone();
            let ssh_passphrase_input = this.inputs.ssh_passphrase.clone();
            let window_handle = window.window_handle();
            let probe = cx.background_executor().spawn(async move {
                match secrets.get(&key) {
                    Ok(Some(_)) | Err(_) => StoredSecretState::Present,
                    Ok(None) => StoredSecretState::Absent,
                }
            });
            cx.spawn(async move |this, cx| {
                let state = probe.await;
                let placeholder = this.update(cx, |this, cx| {
                    this.form.ssh_passphrase_state = state;
                    if state == StoredSecretState::Absent {
                        this.form.clear_stored_ssh_passphrase = false;
                    }
                    cx.notify();
                    this.form.ssh_passphrase_placeholder()
                });
                if let Ok(placeholder) = placeholder {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        ssh_passphrase_input.update(cx, |input, cx| {
                            input.set_placeholder(placeholder, window, cx);
                        });
                    });
                }
            })
            .detach();
        }
        this.refresh_kube_contexts(cx);
        this
    }

    /// Moves pasted MongoDB URI credentials out of the host input into the username/password
    /// fields so the profile only ever stores the sanitized URI.
    fn maybe_split_mongo_userinfo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.form.kind != ServiceKind::MongoDb {
            return;
        }
        let host = self.inputs.host.read(cx).value().to_string();
        if !mongo_uri::is_mongo_uri(&host) || !mongo_uri::has_userinfo(&host) {
            return;
        }
        let Ok((sanitized, user, password)) = mongo_uri::split_userinfo(&host) else {
            return;
        };
        self.form.host = sanitized.clone();
        self.inputs
            .host
            .update(cx, |input, cx| input.set_value(sanitized, window, cx));
        if let Some(user) = user.filter(|user| !user.is_empty()) {
            self.form.username = user.clone();
            self.inputs
                .username
                .update(cx, |input, cx| input.set_value(user, window, cx));
        }
        if let Some(password) = password.filter(|password| !password.is_empty()) {
            self.form.set_secret(password.clone());
            self.inputs
                .secret
                .update(cx, |input, cx| input.set_value(password, window, cx));
        }
        self.clear_field_error(FormField::Host, cx);
        cx.notify();
    }

    /// Reloads the context suggestions of the Kubernetes factory from the typed kubeconfig.
    ///
    /// Reading a kubeconfig touches the filesystem, so it runs on the blocking pool after a short
    /// debounce. Every call bumps [`Self::suggestions_gen`] and replaces the pending task, so a
    /// keystroke cancels the previous debounce and results for an older path are discarded.
    fn refresh_kube_contexts(&mut self, cx: &mut Context<Self>) {
        self.form.kubeconfig_path = self.inputs.kubeconfig_path.read(cx).value().to_string();
        self.suggestions_gen = self.suggestions_gen.wrapping_add(1);
        let generation = self.suggestions_gen;

        let Some(factory) = self.providers.get(ServiceKind::Kubernetes) else {
            self.kube_contexts.clear();
            self.suggestions_task = None;
            cx.notify();
            return;
        };

        let draft = ConnectionProfile {
            id: self.form.id,
            name: self.form.name.clone(),
            kind: self.form.kind,
            environment: self.form.environment,
            read_only: self.form.read_only,
            host: self.form.host.clone(),
            port: None,
            database: non_empty(&self.form.database),
            auth_source: non_empty(&self.form.auth_source),
            auth: AuthMethod::Kubeconfig {
                path: non_empty(&self.form.kubeconfig_path),
                context: self.form.kube_context.trim().to_string(),
            },
            tls: self.form.tls,
            tags: self.form.tags.clone(),
            visible_databases: self.form.visible_databases.clone(),
            color: self.form.color,
            ssh: None,
            dial_addr: None,
        };

        self.suggestions_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(KUBE_CONTEXT_DEBOUNCE).await;
            let task = this.update(cx, |_, cx| {
                runtime::spawn_blocking_io(cx, move || {
                    factory.suggestions(ProfileField::KubeContext, &draft)
                })
            });
            let Ok(task) = task else {
                return;
            };
            let contexts = task.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if this.suggestions_gen != generation {
                    return;
                }
                this.kube_contexts = contexts;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Applies a suggested context to the context input.
    fn select_kube_context(
        &mut self,
        context: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.form.kube_context = context.clone();
        self.inputs
            .kube_context
            .update(cx, |input, cx| input.set_value(context, window, cx));
        self.invalidate_test_state(cx);
        cx.notify();
    }

    /// Selects the TLS enforcement mode.
    fn select_tls_mode(&mut self, tls: TlsMode, cx: &mut Context<Self>) {
        self.form.tls = tls;
        self.invalidate_test_state(cx);
        cx.notify();
    }

    /// Enables or disables the SSH tunnel section.
    fn select_ssh_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.form.ssh_enabled = enabled;
        if !enabled {
            self.clear_field_error(FormField::SshHost, cx);
            self.clear_field_error(FormField::SshPort, cx);
            self.clear_field_error(FormField::SshUsername, cx);
            self.clear_field_error(FormField::SshSecret, cx);
            self.clear_field_error(FormField::SshKeyPath, cx);
        }
        self.invalidate_test_state(cx);
        cx.notify();
    }

    /// Selects the SSH authentication method.
    fn select_ssh_auth_kind(&mut self, auth_kind: SshAuthKind, cx: &mut Context<Self>) {
        self.form.set_ssh_auth_kind(auth_kind);
        self.clear_field_error(FormField::SshSecret, cx);
        self.clear_field_error(FormField::SshKeyPath, cx);
        self.invalidate_test_state(cx);
        cx.notify();
    }

    /// Opens a file picker for the SSH private key path.
    fn browse_ssh_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("Select SSH private key")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.save_error = Some(format!("Could not open the file picker: {error}"));
                        cx.notify();
                    });
                    return;
                }
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let path = path.to_string_lossy().to_string();
            let _ = this.update_in(cx, |this, window, cx| {
                this.form.ssh_key_path = path.clone();
                this.inputs.ssh_key_path.update(cx, |input, cx| {
                    input.set_value(path.clone(), window, cx);
                });
                this.clear_field_error(FormField::SshKeyPath, cx);
                this.invalidate_test_state(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Error message for a form field, if validation reported one.
    pub fn error_for(&self, field: FormField) -> Option<String> {
        self.errors
            .iter()
            .find(|error| error.field == field)
            .map(|error| error.message.clone())
    }

    /// Clears the validation error for `field` (and any cross-field profile error) once the user
    /// edits the corresponding value, so stale messages do not linger.
    fn clear_field_error(&mut self, field: FormField, cx: &mut Context<Self>) {
        let previous_len = self.errors.len();
        self.errors
            .retain(|error| error.field != field && error.field != FormField::Profile);
        if self.errors.len() != previous_len {
            cx.notify();
        }
    }

    fn sync_form(&mut self, cx: &App) {
        self.inputs.kafka.sync(&mut self.form.kafka, cx);
        if self.form.kind == ServiceKind::Kafka && self.form.tls == TlsMode::Disable {
            self.form.kafka.ca_path.clear();
            self.form.kafka.certificate_path.clear();
            self.form.kafka.client_key_path.clear();
        }
        self.form.name = self.inputs.name.read(cx).value().to_string();
        self.form.host = self.inputs.host.read(cx).value().to_string();
        self.form.port = self.inputs.port.read(cx).value().to_string();
        self.form.database = self.inputs.database.read(cx).value().to_string();
        self.form.auth_source = self.inputs.auth_source.read(cx).value().to_string();
        self.form.username = self.inputs.username.read(cx).value().to_string();
        self.form
            .set_secret(self.inputs.secret.read(cx).value().to_string());
        self.form.kubeconfig_path = self.inputs.kubeconfig_path.read(cx).value().to_string();
        self.form.kube_context = self.inputs.kube_context.read(cx).value().to_string();
        self.form.ssh_host = self.inputs.ssh_host.read(cx).value().to_string();
        self.form.ssh_port = self.inputs.ssh_port.read(cx).value().to_string();
        self.form.ssh_username = self.inputs.ssh_username.read(cx).value().to_string();
        self.form
            .set_ssh_password(self.inputs.ssh_password.read(cx).value().to_string());
        self.form.ssh_key_path = self.inputs.ssh_key_path.read(cx).value().to_string();
        self.form
            .set_ssh_passphrase(self.inputs.ssh_passphrase.read(cx).value().to_string());
    }

    fn select_environment(&mut self, environment: Environment, cx: &mut Context<Self>) {
        self.form.set_environment(environment);
        self.clear_field_error(FormField::Confirmation, cx);
        self.invalidate_test_state(cx);
        cx.notify();
    }

    fn select_auth_kind(&mut self, auth_kind: AuthKind, cx: &mut Context<Self>) {
        self.form.auth_kind = auth_kind;
        self.clear_field_error(FormField::Profile, cx);
        self.refresh_kube_contexts(cx);
        self.invalidate_test_state(cx);
        cx.notify();
    }

    /// Bumps the test generation and clears any pending test result or host-key prompt.
    ///
    /// Any edit to a connection parameter invalidates an in-flight `Test Connection` result and
    /// dismisses a host-key prompt that described the previous configuration.
    fn invalidate_test_state(&mut self, cx: &mut Context<Self>) {
        self.test_generation = self.test_generation.wrapping_add(1);
        if !matches!(self.test_state, TestState::Idle) {
            self.test_state = TestState::Idle;
            cx.notify();
        }
    }

    /// Validates the form and starts saving. The dialog closes when the save completes.
    ///
    /// Saving is guarded so a double click cannot start two writes; the flag is reset when the
    /// save fails.
    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }

        self.sync_form(cx);
        self.save_error = None;

        let (profile, changes) = match self.form.to_profile_with_secret_changes() {
            Ok(values) => values,
            Err(errors) => {
                self.errors = errors;
                cx.notify();
                return;
            }
        };

        self.errors.clear();
        self.saving = true;
        cx.notify();
        let task = self.profiles.update(cx, |model, cx| {
            model.save_with_secrets(profile, changes, cx)
        });
        let dialog_id = self.dialog_id;
        let window_handle = window.window_handle();

        cx.spawn(async move |this, cx| match task.await {
            Ok(()) => {
                let _ = window_handle.update(cx, |_, window, cx| match dialog_id {
                    Some(id) => window.close_dialog_by_id(id, cx),
                    None => window.close_dialog(cx),
                });
                let _ = this.update(cx, |this, cx| {
                    this.saving = false;
                    cx.notify();
                });
            }
            Err(err) => {
                let message = err.to_string();
                let _ = this.update(cx, |this, cx| {
                    this.saving = false;
                    this.save_error = Some(message);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn test_connection(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.sync_form(cx);
        self.test_generation = self.test_generation.wrapping_add(1);
        let generation = self.test_generation;

        if !self.providers.supports(self.form.kind) {
            self.test_state = TestState::Failed(format!(
                "No provider is registered for {} yet.",
                self.form.kind.label()
            ));
            cx.notify();
            return;
        }

        let (profile, changes) = match self.form.to_profile_with_secret_changes() {
            Ok(values) => values,
            Err(errors) => {
                self.errors = errors;
                self.test_state = TestState::Idle;
                cx.notify();
                return;
            }
        };

        let providers = self.providers.clone();
        // A secret typed into the form has not been saved yet, so overlay both the primary secret
        // and any unsaved SSH password/passphrase on the persisted backend for this test only.
        // Pending clears hide those entries instead of falling back to them.
        let secrets = test_secret_store(self.secrets.clone(), &profile, &changes);
        let task = runtime::spawn_io(cx, async move {
            let provider = providers.connect(&profile, secrets).await?;
            let result = provider.test_connection().await;
            let _ = provider.disconnect().await;
            result
        });

        self.test_state = TestState::Testing;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.test_generation != generation {
                    return;
                }
                this.test_state = match result {
                    Ok(()) => TestState::Passed("Connection test succeeded.".to_string()),
                    Err(CoreError::SshHostKeyUnknown(host_key)) => {
                        TestState::HostKeyUnknown(host_key)
                    }
                    Err(err) => TestState::Failed(format!("Connection test failed: {err}")),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Trusts the exact host key shown in the prompt, then reruns the connection test.
    fn trust_host_key_and_retry(
        &mut self,
        host_key: SshHostKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match crate::state::AppServices::global(cx)
            .ssh_host_keys
            .trust(&host_key)
        {
            Ok(()) => self.test_connection(window, cx),
            Err(err) => {
                self.test_state = TestState::Failed(format!("Could not trust SSH host key: {err}"));
                cx.notify();
            }
        }
    }

    /// Dismisses the unknown-host-key prompt without trusting the key.
    fn dismiss_host_key_prompt(&mut self, cx: &mut Context<Self>) {
        if matches!(self.test_state, TestState::HostKeyUnknown(_)) {
            self.test_state = TestState::Idle;
            cx.notify();
        }
    }

    fn color_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let is_dark = cx.theme().is_dark();
        let current = self.form.color;
        let trigger_label = current.map(ConnectionColor::label).unwrap_or("No color");
        let entity = cx.entity().downgrade();

        let mut trigger = h_flex().w_full().min_w_0().items_center().gap_2();
        if let Some(color) = current {
            trigger = trigger.child(connection_color::swatch(color, is_dark));
        }
        trigger = trigger.child(div().flex_1().min_w_0().truncate().child(trigger_label));

        Button::new("connection-color")
            .small()
            .outline()
            .w_full()
            .child(trigger)
            .accessibility_label(format!("Color: {trigger_label}"))
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, _, _| {
                let mut menu = menu.min_w(px(170.));
                let no_color_entity = entity.clone();
                menu = menu.item(
                    PopupMenuItem::new("No color")
                        .checked(current.is_none())
                        .on_click(move |_, _, cx| {
                            let _ = no_color_entity.update(cx, |this, cx| {
                                this.form.color = None;
                                cx.notify();
                            });
                        }),
                );
                for &color in ConnectionColor::ALL {
                    let color_entity = entity.clone();
                    let label = color.label();
                    menu = menu.item(
                        PopupMenuItem::element(move |_window, cx| {
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(connection_color::swatch(color, cx.theme().is_dark()))
                                .child(div().flex_1().child(label))
                                .into_any_element()
                        })
                        .accessibility_label(label)
                        .checked(current == Some(color))
                        .on_click(move |_, _, cx| {
                            let _ = color_entity.update(cx, |this, cx| {
                                this.form.color = Some(color);
                                cx.notify();
                            });
                        }),
                    );
                }
                menu
            })
            .into_any_element()
    }

    fn heading(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let prod = self.form.environment == Environment::Prod;
        let accent = env_style::accent_color(self.form.environment, cx);

        v_flex().gap_1().when(prod, |this| {
            this.child(
                v_flex()
                    .gap_1()
                    .p_3()
                    .rounded(theme.radius)
                    .bg(accent.opacity(0.12))
                    .border_1()
                    .border_color(accent)
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(accent)
                            .child("PRODUCTION"),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        "Production connections are read-only by default. Turning \
                                     writes on requires an explicit confirmation.",
                    )),
            )
        })
    }
}

impl Focusable for ConnectionDialogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn labeled(
    label: &'static str,
    control: impl IntoElement,
    error: Option<String>,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .gap_1()
        .w_full()
        .min_w_0()
        .child(section_label(label, cx))
        .child(control)
        .when_some(error, |this, error| {
            this.child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.danger)
                    .child(error),
            )
        })
}

/// Shared section heading style: small, semibold and muted so controls stay dominant.
fn section_label(label: &'static str, cx: &App) -> impl IntoElement {
    div()
        .text_xs()
        .font_semibold()
        .text_color(cx.theme().muted_foreground)
        .child(label)
}

/// Service category subtitle shown under the connection dialog title.
fn service_subtitle(kind: ServiceKind) -> &'static str {
    match kind {
        ServiceKind::Postgres => "PostgreSQL · Relational Database",
        ServiceKind::Mssql => "MSSQL · Relational Database",
        ServiceKind::MySql => "MySQL / MariaDB · Relational Database",
        ServiceKind::MongoDb => "MongoDB · Document Store",
        ServiceKind::Elasticsearch => "Elasticsearch · Search Engine",
        ServiceKind::Redis => "Redis · Key-Value Store",
        ServiceKind::Kafka => "Kafka · Event Streaming",
        ServiceKind::RabbitMq => "RabbitMQ · Message Broker",
        ServiceKind::Minio => "MinIO · Object Storage",
        ServiceKind::Kubernetes => "Kubernetes · Cluster & Terminal",
        ServiceKind::Jenkins => "Jenkins · CI/CD Automation",
    }
}

/// Islands-style card grouping related connection fields.
fn section_card(title: &'static str, children: Vec<AnyElement>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .min_w_0()
        .gap_3()
        .p_3()
        .rounded(px(10.))
        .bg(theme.secondary.opacity(0.45))
        .border_1()
        .border_color(theme.border.opacity(0.75))
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(title),
        )
        .children(children)
}

/// One label/value row of the SSH host key details shown before trusting a key.
fn host_key_detail_row(label: &'static str, value: String, theme: &Theme) -> impl IntoElement {
    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(128.))
                .flex_none()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.foreground)
                .child(value),
        )
}

/// Compact status pill shown next to `Test Connection` in the dialog footer.
fn test_status_pill(state: &TestState, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    match state {
        TestState::Idle => None,
        TestState::Testing => Some(
            h_flex()
                .flex_none()
                .items_center()
                .gap_1()
                .px(px(8.))
                .py(px(3.))
                .rounded(px(12.))
                .bg(theme.muted.opacity(0.3))
                .border_1()
                .border_color(theme.border.opacity(0.75))
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(Spinner::new().xsmall())
                .child("Testing the connection…")
                .into_any_element(),
        ),
        TestState::Passed(message) => Some(
            h_flex()
                .min_w_0()
                .max_w(px(220.))
                .items_center()
                .gap_1()
                .px(px(8.))
                .py(px(3.))
                .rounded(px(12.))
                .bg(theme.success.opacity(0.1))
                .border_1()
                .border_color(theme.success.opacity(0.35))
                .text_xs()
                .text_color(theme.success)
                .child(Icon::from(Lucide::Check).xsmall().text_color(theme.success))
                .child(div().min_w_0().truncate().child(message.clone()))
                .into_any_element(),
        ),
        TestState::Failed(_) | TestState::HostKeyUnknown(_) => None,
    }
}

impl Render for ConnectionDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let environment = self.form.environment;
        let kind = self.form.kind;
        let read_only = self.form.read_only;
        let is_edit = self.form.is_edit;
        let auth_kind = self.form.auth_kind;
        let needs_confirmation = self.form.needs_write_confirmation();
        let prod = environment == Environment::Prod;
        let accent = env_style::accent_color(environment, cx);
        let host_text = self.inputs.host.read(cx).value().to_string();
        let mongo_uri_mode = kind == ServiceKind::MongoDb && mongo_uri::is_mongo_uri(&host_text);
        let username_text = self.inputs.username.read(cx).value().to_string();
        let password_optional =
            auth_kind == AuthKind::Credentials && password_is_optional_for(kind, &username_text);
        let password_label = if password_optional {
            "Password (optional)"
        } else {
            "Password"
        };
        let can_clear_stored_secret =
            is_edit && self.form.has_stored_secret() && kind.allows_empty_password();
        let clear_stored_secret = self.form.clear_stored_secret;

        let mut environment_row = h_flex().flex_wrap().items_center().gap_2();
        for environment in Environment::ALL {
            let active = self.form.environment == environment;
            let accent = env_style::accent_color(environment, cx);
            environment_row = environment_row.child(
                Button::new(format!("environment-{}", env_style::tag_label(environment)))
                    .label(env_style::display_name(environment))
                    .small()
                    .rounded(px(12.))
                    .outline()
                    .when(active, |this| {
                        this.custom(
                            ButtonCustomVariant::new(cx)
                                .color(accent)
                                .foreground(accent)
                                .hover(accent.opacity(0.16))
                                .active(accent.opacity(0.24)),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_environment(environment, cx);
                    })),
            );
        }

        let mut auth_row = h_flex().flex_wrap().items_center().gap_2();
        if kind == ServiceKind::Kafka {
            for mechanism in KafkaAuth::ALL {
                auth_row = auth_row.child(
                    Button::new(format!("kafka-{}", mechanism.label()))
                        .label(mechanism.label())
                        .small()
                        .when(self.form.kafka.mechanism == mechanism, |b| b.primary())
                        .when(self.form.kafka.mechanism != mechanism, |b| b.outline())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.form.kafka.mechanism = mechanism;
                            if mechanism.needs_secret() {
                                this.form.tls = TlsMode::VerifyFull;
                            }
                            this.invalidate_test_state(cx);
                            this.clear_field_error(FormField::Profile, cx);
                            cx.notify();
                        })),
                );
            }
        }
        for auth in kind
            .supported_auth()
            .iter()
            .filter(|a| **a != AuthKind::Kafka)
        {
            auth_row = auth_row.child(
                Button::new(format!("auth-{}", auth.label()))
                    .label(auth.label())
                    .small()
                    .rounded(px(12.))
                    .when(auth_kind == *auth, |this| this.primary())
                    .when(auth_kind != *auth, |this| this.outline())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_auth_kind(*auth, cx);
                        let placeholder = this.form.secret_placeholder();
                        this.inputs.secret.update(cx, |input, cx| {
                            input.set_placeholder(placeholder, window, cx);
                        });
                    })),
            );
        }

        let mut tls_row = h_flex().flex_wrap().items_center().gap_2();
        for tls in TlsMode::ALL {
            if kind == ServiceKind::Kafka
                && (matches!(tls, TlsMode::Prefer | TlsMode::Require)
                    || tls == TlsMode::Disable && self.form.kafka.mechanism.needs_secret())
            {
                continue;
            }
            tls_row = tls_row.child(
                Button::new(format!(
                    "tls-{}",
                    tls.label().to_lowercase().replace(' ', "-")
                ))
                .label(tls.label())
                .small()
                .rounded(px(12.))
                .when(self.form.tls == tls, |this| this.primary())
                .when(self.form.tls != tls, |this| this.outline())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_tls_mode(tls, cx);
                })),
            );
        }

        let mut ssh_auth_row = h_flex().flex_wrap().items_center().gap_2();
        for auth in SshAuthKind::ALL {
            ssh_auth_row = ssh_auth_row.child(
                Button::new(format!(
                    "ssh-auth-{}",
                    auth.label().to_lowercase().replace(' ', "-")
                ))
                .label(auth.label())
                .small()
                .rounded(px(12.))
                .when(self.form.ssh_auth_kind == auth, |this| this.primary())
                .when(self.form.ssh_auth_kind != auth, |this| this.outline())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_ssh_auth_kind(auth, cx);
                })),
            );
        }

        let ssh_fields: AnyElement = match self.form.ssh_auth_kind {
            SshAuthKind::Password => v_flex()
                .gap_1()
                .w_full()
                .min_w_0()
                .child(labeled(
                    "SSH Password",
                    Input::new(&self.inputs.ssh_password).w_full().mask_toggle(),
                    self.error_for(FormField::SshSecret),
                    cx,
                ))
                .when(self.form.has_stored_ssh_password(), |this| {
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Leave empty to keep the stored SSH password."),
                    )
                })
                .into_any_element(),
            SshAuthKind::PrivateKey => {
                let mut fields = v_flex()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(labeled(
                        "Private Key Path",
                        h_flex()
                            .gap_2()
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.inputs.ssh_key_path).w_full()),
                            )
                            .child(
                                Button::new("ssh-key-browse")
                                    .outline()
                                    .label("Browse…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.browse_ssh_key(window, cx);
                                    })),
                            ),
                        self.error_for(FormField::SshKeyPath),
                        cx,
                    ))
                    .child(labeled(
                        "Passphrase (optional)",
                        Input::new(&self.inputs.ssh_passphrase)
                            .w_full()
                            .mask_toggle(),
                        None,
                        cx,
                    ));
                if self.form.has_stored_ssh_passphrase() {
                    fields = fields.child(
                        v_flex()
                            .gap_1()
                            .w_full()
                            .min_w_0()
                            .child(
                                Checkbox::new("ssh-clear-stored-passphrase")
                                    .checked(self.form.clear_stored_ssh_passphrase)
                                    .label("Clear stored passphrase")
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.form.clear_stored_ssh_passphrase = *checked;
                                        this.invalidate_test_state(cx);
                                        this.clear_field_error(FormField::Profile, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .pl(px(24.))
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(
                                        "Save without a passphrase and remove the stored passphrase.",
                                    ),
                            ),
                    );
                }
                fields.into_any_element()
            }
            SshAuthKind::Agent => div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(
                    "Uses the SSH agent from SSH_AUTH_SOCK on Unix, or the OpenSSH agent or \
                     Pageant on Windows.",
                )
                .into_any_element(),
        };

        let ssh_card: Option<AnyElement> = if kind.supports_ssh_tunnel() {
            let mut children = vec![
                Checkbox::new("connection-ssh-enabled")
                    .checked(self.form.ssh_enabled)
                    .label("Use SSH tunnel")
                    .on_change(cx.listener(|this, checked, _, cx| {
                        this.select_ssh_enabled(*checked, cx);
                    }))
                    .into_any_element(),
            ];
            if self.form.ssh_enabled {
                children.push(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .w_full()
                        .min_w_0()
                        .child(div().flex_1().min_w_0().child(labeled(
                            "SSH Host",
                            Input::new(&self.inputs.ssh_host).w_full(),
                            self.error_for(FormField::SshHost),
                            cx,
                        )))
                        .child(div().w(px(120.)).flex_shrink_0().child(labeled(
                            "SSH Port",
                            Input::new(&self.inputs.ssh_port).w_full(),
                            self.error_for(FormField::SshPort),
                            cx,
                        )))
                        .into_any_element(),
                );
                children.push(
                    labeled(
                        "SSH Username",
                        Input::new(&self.inputs.ssh_username).w_full(),
                        self.error_for(FormField::SshUsername),
                        cx,
                    )
                    .into_any_element(),
                );
                children.push(
                    v_flex()
                        .gap_2()
                        .w_full()
                        .min_w_0()
                        .child(section_label("SSH Authentication", cx))
                        .child(ssh_auth_row)
                        .child(ssh_fields)
                        .into_any_element(),
                );
            }
            Some(section_card("SSH TUNNEL", children, cx).into_any_element())
        } else {
            None
        };

        let context_suggestions = h_flex()
            .flex_wrap()
            .gap_1()
            .items_center()
            .when(!self.kube_contexts.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Contexts:"),
                )
            })
            .children(
                self.kube_contexts
                    .iter()
                    .enumerate()
                    .map(|(index, context)| {
                        Button::new(format!("kube-context-{index}"))
                            .label(context.clone())
                            .small()
                            .outline()
                            .on_click(cx.listener({
                                let context = context.clone();
                                move |this, _, window, cx| {
                                    this.select_kube_context(context.clone(), window, cx);
                                }
                            }))
                    })
                    .collect::<Vec<_>>(),
            );
        let kube_context_control = v_flex()
            .gap_2()
            .child(Input::new(&self.inputs.kube_context).w_full())
            .when(!self.kube_contexts.is_empty(), |this| {
                this.child(context_suggestions)
            });

        let auth_fields: AnyElement = match auth_kind {
            AuthKind::Kafka => self.kafka_fields(cx),
            AuthKind::Credentials => {
                let mut fields = v_flex().gap_2().w_full().min_w_0().child(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .w_full()
                        .min_w_0()
                        .child(div().flex_1().min_w_0().child(labeled(
                            "Username",
                            Input::new(&self.inputs.username).w_full(),
                            self.error_for(FormField::Username),
                            cx,
                        )))
                        .child(div().flex_1().min_w_0().child(labeled(
                            password_label,
                            Input::new(&self.inputs.secret).w_full().mask_toggle(),
                            self.error_for(FormField::Secret),
                            cx,
                        ))),
                );
                if can_clear_stored_secret {
                    fields = fields.child(
                        v_flex()
                            .gap_1()
                            .w_full()
                            .min_w_0()
                            .child(
                                Checkbox::new("connection-clear-stored-secret")
                                    .checked(clear_stored_secret)
                                    .label("Clear stored password")
                                    .on_change(cx.listener(|this, checked, _, cx| {
                                        this.form.clear_stored_secret = *checked;
                                        this.invalidate_test_state(cx);
                                        this.clear_field_error(FormField::Secret, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .pl(px(24.))
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("Save without a password and remove the stored secret."),
                            ),
                    );
                }
                fields.into_any_element()
            }
            AuthKind::ApiToken => v_flex()
                .gap_3()
                .w_full()
                .min_w_0()
                .when(!hides_token_username(kind), |this| {
                    this.child(labeled(
                        "Username (optional)",
                        Input::new(&self.inputs.username).w_full(),
                        self.error_for(FormField::Username),
                        cx,
                    ))
                })
                .child(labeled(
                    if kind == ServiceKind::Elasticsearch {
                        "API key"
                    } else {
                        "Token"
                    },
                    Input::new(&self.inputs.secret).w_full().mask_toggle(),
                    self.error_for(FormField::Secret),
                    cx,
                ))
                .into_any_element(),
            AuthKind::Kubeconfig => v_flex()
                .gap_3()
                .w_full()
                .min_w_0()
                .child(labeled(
                    "Kubeconfig path (optional)",
                    Input::new(&self.inputs.kubeconfig_path).w_full(),
                    None,
                    cx,
                ))
                .child(labeled(
                    "Context",
                    kube_context_control,
                    self.error_for(FormField::KubeContext),
                    cx,
                ))
                .into_any_element(),
            AuthKind::WindowsAuth => div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Uses the signed-in Windows account.")
                .into_any_element(),
        };

        let general_card = section_card(
            "GENERAL",
            vec![
                h_flex()
                    .gap_3()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .child(div().flex_1().min_w_0().child(labeled(
                        "Name",
                        Input::new(&self.inputs.name).w_full(),
                        self.error_for(FormField::Name),
                        cx,
                    )))
                    .child(div().w(px(150.)).flex_shrink_0().child(labeled(
                        "Color",
                        self.color_picker(cx),
                        None,
                        cx,
                    )))
                    .into_any_element(),
                v_flex()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .child(section_label("Environment", cx))
                    .child(environment_row)
                    .into_any_element(),
            ],
            cx,
        );

        let mut server_children = vec![
            h_flex()
                .gap_3()
                .items_start()
                .w_full()
                .min_w_0()
                .child(div().flex_1().min_w_0().child(labeled(
                    if kind == ServiceKind::Kafka {
                        "Bootstrap brokers (comma-separated)"
                    } else if kind == ServiceKind::Kubernetes {
                        "API server URL"
                    } else {
                        "Host"
                    },
                    Input::new(&self.inputs.host).w_full(),
                    self.error_for(FormField::Host),
                    cx,
                )))
                .when(kind != ServiceKind::Kubernetes, |this| {
                    this.child(
                        div()
                            .w(px(120.))
                            .flex_shrink_0()
                            .when(mongo_uri_mode, |this| this.opacity(0.55))
                            .child(labeled(
                                "Port",
                                Input::new(&self.inputs.port)
                                    .w_full()
                                    .disabled(mongo_uri_mode),
                                self.error_for(FormField::Port),
                                cx,
                            )),
                    )
                })
                .into_any_element(),
        ];

        if kind.supports_ssh_tunnel() && self.form.ssh_enabled {
            server_children.push(
                div()
                    .id("connection-ssh-host-hint")
                    .debug_selector(|| "connection-ssh-host-hint".to_string())
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Resolved from the SSH server; localhost means the SSH server itself.")
                    .into_any_element(),
            );
        }

        match kind {
            ServiceKind::Kubernetes => server_children.push(
                labeled(
                    "Default Namespace",
                    Input::new(&self.inputs.database).w_full(),
                    None,
                    cx,
                )
                .into_any_element(),
            ),
            ServiceKind::MongoDb => server_children.push(
                h_flex()
                    .gap_3()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .child(div().flex_1().min_w_0().child(labeled(
                        "Database (optional)",
                        Input::new(&self.inputs.database).w_full(),
                        None,
                        cx,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled(
                        "Auth source (optional)",
                        Input::new(&self.inputs.auth_source).w_full(),
                        None,
                        cx,
                    )))
                    .into_any_element(),
            ),
            ServiceKind::Postgres | ServiceKind::Mssql | ServiceKind::MySql => {
                let db_hint = match kind {
                    ServiceKind::Postgres => {
                        "Defaults to \"postgres\". Specify a database if your role cannot connect to \"postgres\"."
                    }
                    ServiceKind::MySql => "Defaults to the first database your account can access.",
                    _ => {
                        "Defaults to your login's default database. Specify a database if your account cannot open it."
                    }
                };
                server_children.push(
                    v_flex()
                        .gap_1()
                        .w_full()
                        .min_w_0()
                        .child(labeled(
                            "Database (optional)",
                            Input::new(&self.inputs.database).w_full(),
                            None,
                            cx,
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(db_hint),
                        )
                        .into_any_element(),
                );
            }
            _ => {}
        }

        if kind.supports_tls_mode() {
            let tls_hint = match kind {
                ServiceKind::Kafka => "Verify Full checks every broker certificate and hostname.",
                ServiceKind::MongoDb => {
                    "Prefer uses verified TLS for mongodb+srv:// URIs and plaintext for plain \
                     hosts. Require encrypts the connection; Verify Full also checks the \
                     certificate chain and host name."
                }
                ServiceKind::Elasticsearch => {
                    "Prefer and Verify Full use HTTPS and check the certificate. Require uses \
                     HTTPS without checking it. Disable uses plain HTTP, and so does Prefer when \
                     the host starts with http://."
                }
                _ => {
                    "Require encrypts the connection; Verify Full also checks the \
                     certificate chain and host name."
                }
            };
            server_children.push(
                v_flex()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .child(section_label("TLS Mode", cx))
                    .child(tls_row)
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(tls_hint),
                    )
                    .into_any_element(),
            );
        }
        let server_card = section_card("SERVER & SECURITY", server_children, cx);

        let safety_row = v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .p_3()
            .rounded(px(8.))
            .bg(if read_only {
                theme.success.opacity(0.07)
            } else {
                theme.secondary.opacity(0.5)
            })
            .border_1()
            .border_color(if read_only {
                theme.success.opacity(0.35)
            } else {
                theme.border.opacity(0.75)
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .child(Icon::from(Lucide::Lock).small().text_color(if read_only {
                        theme.success
                    } else {
                        theme.muted_foreground
                    }))
                    .child(
                        Checkbox::new("connection-read-only")
                            .checked(read_only)
                            .label("Read-only (recommended)")
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.form.set_read_only(*checked);
                                this.clear_field_error(FormField::Confirmation, cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .pl(px(24.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Write operations are blocked on read-only connections."),
            )
            .into_any_element();

        let mut auth_children = vec![
            v_flex()
                .gap_2()
                .w_full()
                .min_w_0()
                .child(section_label("Authentication", cx))
                .child(auth_row)
                .child(auth_fields)
                .when(is_edit && self.form.has_stored_secret(), |this| {
                    let hint = if can_clear_stored_secret {
                        "Leave the password field empty to keep the stored secret, or check \
                             Clear stored password to remove it."
                    } else {
                        "Leave the password/token field empty to keep the stored secret."
                    };
                    this.child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(hint),
                    )
                })
                .into_any_element(),
            if kind == ServiceKind::Kafka {
                div()
                    .child("Read-only topic and record browsing")
                    .into_any_element()
            } else {
                safety_row
            },
        ];
        if needs_confirmation {
            auth_children.push(
                v_flex()
                    .gap_1()
                    .p_3()
                    .rounded(px(8.))
                    .bg(theme.danger.opacity(0.08))
                    .border_1()
                    .border_color(theme.danger)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.danger)
                            .child("Writes are enabled on a production connection."),
                    )
                    .child(
                        Checkbox::new("connection-prod-confirm")
                            .checked(self.form.write_confirmation)
                            .label(
                                env_style::write_confirmation_label(environment)
                                    .unwrap_or("I understand writes affect production"),
                            )
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.form.write_confirmation = *checked;
                                this.clear_field_error(FormField::Confirmation, cx);
                                cx.notify();
                            })),
                    )
                    .when_some(self.error_for(FormField::Confirmation), |this, error| {
                        this.child(div().text_xs().text_color(theme.danger).child(error))
                    })
                    .into_any_element(),
            );
        }
        let auth_card = section_card("AUTHENTICATION & SAFETY", auth_children, cx);

        v_flex()
            .id("connection-dialog")
            .debug_selector(|| "connection-dialog".to_string())
            .gap_3()
            .p_1()
            .when(prod, |this| this.border_t_4().border_color(accent))
            .child(self.heading(cx))
            .when_some(self.save_error.clone(), |this, error| {
                this.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .p_3()
                        .rounded(px(8.))
                        .bg(theme.danger.opacity(0.1))
                        .border_1()
                        .border_color(theme.danger.opacity(0.35))
                        .text_sm()
                        .text_color(theme.danger)
                        .child(error),
                )
            })
            .child(general_card)
            .child(server_card)
            .when_some(ssh_card, |this, card| this.child(card))
            .child(auth_card)
    }
}

/// Dialog header with the service icon, concrete dialog name and service category.
fn dialog_heading(kind: ServiceKind, is_edit: bool, cx: &App) -> impl IntoElement + 'static {
    let action = if is_edit { "Edit" } else { "New" };
    let selector = format!("connection-dialog-title-{}", kind.label().to_lowercase());
    let theme = cx.theme();
    h_flex()
        .gap_3()
        .items_center()
        .debug_selector(move || selector.clone())
        .child(service_brand_icon(kind, px(22.)))
        .child(
            v_flex()
                .min_w_0()
                .gap_0p5()
                .child(
                    div()
                        .text_lg()
                        .font_semibold()
                        .child(format!("{action} {} Connection", kind.label())),
                )
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.muted_foreground)
                        .child(service_subtitle(kind)),
                ),
        )
}

/// Opens the edit dialog for an existing connection profile.
pub fn open_edit_connection_dialog(
    profile: ConnectionProfile,
    profiles: Entity<ProfilesModel>,
    window: &mut Window,
    cx: &mut App,
) {
    open_connection_dialog_inner(Some(profile), None, profiles, window, cx);
}

/// Opens a new-connection dialog fixed to `kind`.
pub fn open_new_connection_dialog(
    kind: ServiceKind,
    profiles: Entity<ProfilesModel>,
    window: &mut Window,
    cx: &mut App,
) {
    open_connection_dialog_inner(None, Some(kind), profiles, window, cx);
}

fn open_connection_dialog_inner(
    profile: Option<ConnectionProfile>,
    initial_kind: Option<ServiceKind>,
    profiles: Entity<ProfilesModel>,
    window: &mut Window,
    cx: &mut App,
) {
    let is_edit = profile.is_some();
    let kind = profile
        .as_ref()
        .map(|profile| profile.kind)
        .or(initial_kind)
        .unwrap_or(ServiceKind::Postgres);
    let view = cx.new(|cx| ConnectionDialogView::new(profile, initial_kind, profiles, window, cx));
    let dialog_view = view.clone();

    let dialog_id = window.open_dialog(cx, move |dialog, _window, cx| {
        let save_view = dialog_view.clone();
        let test_view = dialog_view.clone();
        let trust_view = dialog_view.clone();
        let dismiss_view = dialog_view.clone();
        let (saving, supports_test, kind_label, test_state) = {
            let state = save_view.read(cx);
            (
                state.saving,
                state.providers.supports(state.form.kind),
                state.form.kind.label(),
                state.test_state.clone(),
            )
        };
        let testing = matches!(test_state, TestState::Testing);
        let theme = cx.theme().clone();

        let mut left = h_flex().flex_1().min_w_0().items_center().gap_2().child(
            Button::new("connection-test")
                .small()
                .label("Test Connection")
                .loading(testing)
                .disabled(!supports_test)
                .tooltip(if supports_test {
                    "Verify the connection with the selected provider"
                } else {
                    "No provider is registered for this service kind yet"
                })
                .on_click(move |_, window, cx| {
                    test_view.update(cx, |this, cx| this.test_connection(window, cx));
                }),
        );
        if !supports_test {
            left = left.child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{kind_label} provider arrives in a later phase.")),
            );
        } else if let Some(pill) = test_status_pill(&test_state, cx) {
            left = left.child(pill);
        }

        let right =
            h_flex()
                .flex_none()
                .items_center()
                .gap_2()
                .child(
                    div().w(px(84.)).h(px(32.)).flex_none().child(
                        DialogClose::new().trigger(|button| button.label("Cancel").w_full()),
                    ),
                )
                .child(
                    Button::new("connection-save")
                        .primary()
                        .label("Save")
                        .loading(saving)
                        .disabled(saving)
                        .on_click(move |_, window, cx| {
                            save_view.update(cx, |this, cx| this.save(window, cx));
                        }),
                );

        let test_error = match &test_state {
            TestState::Failed(message) => Some(message.clone()),
            _ => None,
        };
        let host_key_unknown = match &test_state {
            TestState::HostKeyUnknown(host_key) => Some((**host_key).clone()),
            _ => None,
        };

        let footer_row = h_flex()
            .w_full()
            .min_w_0()
            .justify_between()
            .items_center()
            .gap_2()
            .child(left)
            .child(right);

        dialog
            .title(dialog_heading(kind, is_edit, cx))
            .w(px(580.))
            .child(dialog_view.clone())
            .footer(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .when_some(host_key_unknown, |this, host_key| {
                        let trust_key = host_key.clone();
                        this.child(
                            v_flex()
                                .id("connection-host-key-prompt")
                                .debug_selector(|| "connection-host-key-prompt".to_string())
                                .w_full()
                                .min_w_0()
                                .gap_2()
                                .p_3()
                                .rounded(px(8.))
                                .bg(theme.warning.opacity(0.1))
                                .border_1()
                                .border_color(theme.warning.opacity(0.45))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::from(Lucide::TriangleAlert)
                                                .small()
                                                .text_color(theme.warning),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_semibold()
                                                .text_color(theme.warning)
                                                .child("SSH host key is not trusted"),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(
                                            "Verify the fingerprint with your server \
                                                 administrator before trusting this host.",
                                        ),
                                )
                                .child(host_key_detail_row(
                                    "Bastion",
                                    format!("{}:{}", host_key.host, host_key.port),
                                    &theme,
                                ))
                                .child(host_key_detail_row(
                                    "Algorithm",
                                    host_key.algorithm.clone(),
                                    &theme,
                                ))
                                .child(host_key_detail_row(
                                    "SHA-256 fingerprint",
                                    host_key.fingerprint_sha256.clone(),
                                    &theme,
                                ))
                                .child(
                                    h_flex()
                                        .w_full()
                                        .justify_end()
                                        .gap_2()
                                        .child(
                                            Button::new("connection-host-key-cancel")
                                                .debug_selector(|| {
                                                    "connection-host-key-cancel".to_string()
                                                })
                                                .outline()
                                                .label("Cancel")
                                                .on_click({
                                                    let dismiss_view = dismiss_view.clone();
                                                    move |_, _, cx| {
                                                        dismiss_view.update(cx, |this, cx| {
                                                            this.dismiss_host_key_prompt(cx);
                                                        });
                                                    }
                                                }),
                                        )
                                        .child(
                                            Button::new("connection-host-key-trust")
                                                .debug_selector(|| {
                                                    "connection-host-key-trust".to_string()
                                                })
                                                .danger()
                                                .label("Trust & Retry")
                                                .on_click({
                                                    let trust_view = trust_view.clone();
                                                    let key = trust_key.clone();
                                                    move |_, window, cx| {
                                                        trust_view.update(cx, |this, cx| {
                                                            this.trust_host_key_and_retry(
                                                                key.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                    }
                                                }),
                                        ),
                                ),
                        )
                    })
                    .when_some(test_error, |this, message| {
                        this.child(
                            h_flex()
                                .id("connection-test-error")
                                .debug_selector(|| "connection-test-error".to_string())
                                .w_full()
                                .min_w_0()
                                .items_start()
                                .gap_2()
                                .px(px(10.))
                                .py(px(8.))
                                .rounded(px(8.))
                                .bg(theme.danger.opacity(0.1))
                                .border_1()
                                .border_color(theme.danger.opacity(0.35))
                                .text_xs()
                                .text_color(theme.danger)
                                .child(
                                    div().pt(px(1.)).flex_none().child(
                                        Icon::from(Lucide::TriangleAlert)
                                            .xsmall()
                                            .text_color(theme.danger),
                                    ),
                                )
                                .child(div().flex_1().min_w_0().whitespace_normal().child(message)),
                        )
                    })
                    .child(footer_row),
            )
    });

    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::Root;
    use gpui_kit::component::input::{InputEvent, InputState};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};
    use kestrel_core::{
        AuthKind, AuthMethod, ConnectionColor, ConnectionProfile, ConnectionProvider, CoreError,
        CoreResult, Environment, InMemoryProfileStore, InMemorySecretStore, KafkaAuth,
        ProfileSecretChanges, ProfileService, ProviderFactory, ProviderRegistry, SecretChange,
        SecretKey, SecretStore, ServiceKind, SshAuth, SshHostKey, SshTunnel, TlsMode,
    };
    use tokio::sync::Semaphore;
    use uuid::Uuid;

    use super::{
        ConnectionDialogView, ConnectionFormData, ConnectionInputs, FormField, SshAuthKind,
        StoredSecretState, TestState, test_secret_store,
    };
    use crate::runtime::TokioRuntime;
    use crate::state::{AppServices, ProfilesModel};
    use crate::test_support::TestAiAssistant;

    fn valid_form() -> ConnectionFormData {
        let mut form = ConnectionFormData::new();
        form.name = "primary".to_string();
        form.host = "localhost".to_string();
        form.username = "app".to_string();
        form.secret = "hunter2".to_string();
        form
    }

    fn edit_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile
    }

    fn edit_form() -> ConnectionFormData {
        ConnectionFormData::from_profile(&edit_profile())
    }

    #[test]
    fn for_kind_sets_default_port_and_auth_for_every_service() {
        for kind in ServiceKind::ALL {
            let form = ConnectionFormData::for_kind(kind);
            assert_eq!(form.kind, kind);
            assert_eq!(
                form.port,
                kind.default_port()
                    .map(|port| port.to_string())
                    .unwrap_or_default(),
                "default port for {kind:?}"
            );
            let expected_auth = match kind {
                ServiceKind::Postgres
                | ServiceKind::Mssql
                | ServiceKind::MySql
                | ServiceKind::Redis
                | ServiceKind::RabbitMq
                | ServiceKind::Minio
                | ServiceKind::MongoDb
                | ServiceKind::Elasticsearch => AuthKind::Credentials,
                ServiceKind::Kafka => AuthKind::Kafka,
                ServiceKind::Kubernetes => AuthKind::Kubeconfig,
                ServiceKind::Jenkins => AuthKind::ApiToken,
            };
            assert_eq!(
                form.auth_kind, expected_auth,
                "default authentication for {kind:?}"
            );
        }
    }

    #[test]
    fn kafka_client_key_and_password_are_separate_and_redacted() {
        let mut form = ConnectionFormData::for_kind(ServiceKind::Kafka);
        form.name = "Kafka".into();
        form.host = "localhost".into();
        form.kafka.mechanism = KafkaAuth::ScramSha512;
        form.username = "user".into();
        form.secret = "password-value".into();
        form.kafka.certificate_path = "test.pem".into();
        form.kafka.client_key_path = "key.pem".into();
        let (profile, changes) = form.to_profile_with_secret_changes().unwrap();
        assert!(profile.read_only);
        assert_eq!(profile.secret_keys().len(), 1);
        let serialized = serde_json::to_string(&profile).unwrap();
        assert!(serialized.contains("key.pem"));
        assert!(!serialized.contains(&form.secret));
        assert!(!format!("{form:?} {changes:?}").contains(&form.secret));
        let (edited, changes) = ConnectionFormData::from_profile(&profile)
            .to_profile_with_secret_changes()
            .unwrap();
        assert_eq!(edited, profile);
        assert_eq!(changes.primary, SecretChange::Keep);
    }

    #[test]
    fn valid_form_builds_a_profile_and_secret() {
        let form = valid_form();
        let (profile, secret) = form.to_profile().expect("valid form");

        assert_eq!(profile.id, form.id);
        assert_eq!(profile.name, "primary");
        assert_eq!(profile.host, "localhost");
        assert_eq!(profile.port, Some(5432));
        assert_eq!(profile.database, None);
        assert_eq!(profile.environment, Environment::Dev);
        assert!(!profile.read_only);
        assert_eq!(secret.as_deref(), Some("hunter2"));
        assert_eq!(profile.auth.kind(), AuthKind::Credentials);
    }

    #[test]
    fn blank_name_and_host_are_rejected() {
        let mut form = valid_form();
        form.name = "   ".to_string();
        form.host = "".to_string();

        let errors = form.to_profile().unwrap_err();
        assert!(errors.iter().any(|error| error.field == FormField::Name));
        assert!(errors.iter().any(|error| error.field == FormField::Host));
    }

    #[test]
    fn invalid_port_is_rejected() {
        for port in ["not-a-port", "0", "70000", "-1"] {
            let mut form = valid_form();
            form.port = port.to_string();
            let errors = form.to_profile().unwrap_err();
            assert!(
                errors.iter().any(|error| error.field == FormField::Port),
                "port {port} should be rejected"
            );
        }
    }

    #[test]
    fn kind_change_updates_default_port_only_when_untouched() {
        let mut form = ConnectionFormData::new();
        assert_eq!(form.port, "5432");

        form.set_kind(ServiceKind::Mssql);
        assert_eq!(form.port, "1433");

        form.port = "1500".to_string();
        form.set_kind(ServiceKind::Redis);
        assert_eq!(form.port, "1500");
    }

    #[test]
    fn kind_change_replaces_unsupported_auth() {
        let mut form = ConnectionFormData::new();
        assert_eq!(form.auth_kind, AuthKind::Credentials);

        form.set_kind(ServiceKind::Kubernetes);
        assert_eq!(form.auth_kind, AuthKind::Kubeconfig);

        form.set_kind(ServiceKind::Jenkins);
        assert_eq!(form.auth_kind, AuthKind::ApiToken);
    }

    #[test]
    fn switching_to_prod_forces_read_only() {
        let mut form = valid_form();
        assert!(!form.read_only);

        form.set_environment(Environment::Prod);
        assert_eq!(form.environment, Environment::Prod);
        assert!(form.read_only);
        assert_eq!(form.read_only_user_override, Some(false));
    }

    #[test]
    fn switching_away_from_prod_restores_the_previous_choice() {
        let mut form = valid_form();
        form.set_read_only(true);

        form.set_environment(Environment::Prod);
        assert!(form.read_only);

        form.set_environment(Environment::Dev);
        assert!(
            form.read_only,
            "the user's earlier read-only choice returns"
        );

        let mut writable = valid_form();
        writable.set_environment(Environment::Prod);
        writable.set_environment(Environment::Test);
        assert!(!writable.read_only);
    }

    #[test]
    fn prod_writes_are_blocked_without_the_confirmation_checkbox() {
        let mut form = valid_form();
        form.set_environment(Environment::Prod);
        form.set_read_only(false);
        assert!(form.needs_write_confirmation());

        let errors = form.to_profile().unwrap_err();
        assert!(
            errors
                .iter()
                .any(|error| error.field == FormField::Confirmation)
        );

        form.write_confirmation = true;
        let (profile, _) = form.to_profile().expect("confirmed production write");
        assert!(!profile.read_only);
        assert_eq!(profile.environment, Environment::Prod);
    }

    #[test]
    fn edit_mode_empty_secret_keeps_the_existing_key() {
        let mut form = edit_form();
        form.secret.clear();

        let (profile, secret) = form.to_profile().expect("edit form");
        assert_eq!(secret, None, "empty secret must not overwrite the keyring");
        assert_eq!(
            profile.auth.secret_key().cloned(),
            form.existing_secret_key,
            "the existing keyring entry must be preserved"
        );
        assert_eq!(
            profile.auth.secret_key().unwrap().as_str(),
            format!("profile:{}", form.id)
        );
    }

    #[test]
    fn edit_mode_new_secret_is_returned() {
        let mut form = edit_form();
        form.secret = "rotated".to_string();

        let (_, secret) = form.to_profile().expect("edit form");
        assert_eq!(secret.as_deref(), Some("rotated"));
    }

    #[test]
    fn switching_from_windows_auth_to_credentials_requires_a_secret() {
        let profile = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            "localhost",
            AuthMethod::WindowsAuth,
        );
        let mut form = ConnectionFormData::from_profile(&profile);
        assert!(form.existing_secret_key.is_none());

        form.auth_kind = AuthKind::Credentials;
        form.username = "app".to_string();

        let errors = form.to_profile().unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == FormField::Secret),
            "switching to credentials must require a new secret"
        );

        form.secret = "typed-password".to_string();
        let (profile, secret) = form.to_profile().expect("secret provided");
        assert_eq!(secret.as_deref(), Some("typed-password"));
        assert!(profile.auth.secret_key().is_some());
    }

    #[test]
    fn switching_from_kubeconfig_to_api_token_requires_a_secret() {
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
        let mut form = ConnectionFormData::from_profile(&profile);
        assert!(form.existing_secret_key.is_none());

        form.auth_kind = AuthKind::ApiToken;
        form.host = "https://rancher.internal".to_string();

        let errors = form.to_profile().unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == FormField::Secret),
            "switching to an API token must require a new secret"
        );

        form.secret = "typed-token".to_string();
        let (profile, secret) = form.to_profile().expect("token provided");
        assert_eq!(secret.as_deref(), Some("typed-token"));
        assert_eq!(profile.auth.kind(), AuthKind::ApiToken);
    }

    #[test]
    fn kubeconfig_does_not_require_a_host() {
        let mut form = ConnectionFormData::new();
        form.name = "cluster".to_string();
        form.host = String::new();
        form.set_kind(ServiceKind::Kubernetes);
        form.auth_kind = AuthKind::Kubeconfig;
        form.kube_context = "minikube".to_string();

        let (profile, secret) = form.to_profile().expect("kubeconfig form");
        assert!(profile.validate().is_ok());
        assert_eq!(secret, None);
        assert_eq!(profile.port, None);
    }

    #[test]
    fn redis_allows_an_empty_username() {
        let mut form = ConnectionFormData::new();
        form.name = "cache".to_string();
        form.host = "localhost".to_string();
        form.username = String::new();
        form.secret = "password".to_string();
        form.set_kind(ServiceKind::Redis);

        let (profile, _) = form.to_profile().expect("redis form");
        assert_eq!(profile.kind, ServiceKind::Redis);
        assert_eq!(profile.port, Some(6379));
    }

    #[test]
    fn passwordless_redis_profile_has_no_secret() {
        let mut form = ConnectionFormData::for_kind(ServiceKind::Redis);
        form.name = "cache".to_string();
        form.host = "localhost".to_string();
        form.username = String::new();
        form.secret = String::new();

        assert!(form.password_is_optional());
        let (profile, secret) = form.to_profile().expect("passwordless redis form");
        assert_eq!(secret, None);
        assert_eq!(profile.kind, ServiceKind::Redis);
        assert!(matches!(
            profile.auth,
            AuthMethod::Credentials { ref username, .. } if username.is_empty()
        ));

        // A Redis ACL username is not the implicit `default` user and requires a password.
        form.username = "app".to_string();
        assert!(!form.password_is_optional());
        let errors = form.to_profile().unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == FormField::Secret),
            "{errors:?}"
        );

        form.username = "   ".to_string();
        assert!(form.to_profile().is_ok());
    }

    #[test]
    fn redis_password_only_and_acl_credentials_still_work() {
        let mut form = ConnectionFormData::for_kind(ServiceKind::Redis);
        form.name = "cache".to_string();
        form.host = "localhost".to_string();
        form.username = String::new();
        form.secret = "only-a-password".to_string();

        let (profile, secret) = form.to_profile().expect("password-only redis form");
        assert_eq!(secret.as_deref(), Some("only-a-password"));
        assert!(matches!(
            profile.auth,
            AuthMethod::Credentials { ref username, .. } if username.is_empty()
        ));

        form.username = "app".to_string();
        form.secret = "s3cret".to_string();
        let (profile, secret) = form.to_profile().expect("acl redis form");
        assert_eq!(secret.as_deref(), Some("s3cret"));
        assert!(matches!(
            profile.auth,
            AuthMethod::Credentials { ref username, .. } if username == "app"
        ));
    }

    #[test]
    fn editing_redis_profile_can_clear_the_stored_password() {
        let mut profile = ConnectionProfile::new(
            "cache",
            ServiceKind::Redis,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        let key = SecretKey::for_profile(profile.id);
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: key.clone(),
        };
        let mut form = ConnectionFormData::from_profile(&profile);
        assert!(form.existing_secret_key.is_some());
        assert!(!form.clears_stored_secret());

        // Leaving the field empty keeps the stored secret unless clearing is requested.
        let (kept_profile, secret) = form.to_profile().expect("edit form");
        assert_eq!(secret, None);
        assert!(!form.clears_stored_secret());
        assert_eq!(kept_profile.auth.secret_key(), Some(&key));
        assert_eq!(
            kept_profile.auth.secret_key(),
            form.existing_secret_key.as_ref()
        );

        form.clear_stored_secret = true;
        assert!(form.clears_stored_secret());
        // Clearing leaves no password, so a Redis ACL username is only valid once removed.
        let errors = form.to_profile().unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == FormField::Secret),
            "{errors:?}"
        );
        form.username.clear();
        let (cleared_profile, secret) = form.to_profile().expect("clear stored password");
        assert_eq!(secret, None, "clearing must not write a new secret");
        assert_eq!(cleared_profile.auth.secret_key(), Some(&key));

        // A newly typed password replaces the stored one instead of deleting it.
        form.username = "app".to_string();
        form.set_secret("rotated");
        assert!(!form.clears_stored_secret());
        let (_, secret) = form.to_profile().expect("replace stored password");
        assert_eq!(secret.as_deref(), Some("rotated"));
    }

    #[test]
    fn typing_a_new_password_clears_a_pending_clear_request() {
        let mut profile = ConnectionProfile::new(
            "cache",
            ServiceKind::Redis,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: String::new(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        let key = SecretKey::for_profile(profile.id);
        profile.auth = AuthMethod::Credentials {
            username: String::new(),
            secret_key: key,
        };
        let mut form = ConnectionFormData::from_profile(&profile);
        form.clear_stored_secret = true;
        assert!(form.clears_stored_secret());

        form.set_secret("rotated");
        assert!(
            !form.clear_stored_secret,
            "typing a password unchecks clear"
        );
        assert!(!form.clears_stored_secret());
        assert_eq!(form.secret, "rotated");

        form.set_secret(String::new());
        assert!(!form.clear_stored_secret);
    }

    #[test]
    fn editing_saved_passwordless_profiles_with_absent_secret_requires_username_password() {
        for kind in [ServiceKind::MongoDb, ServiceKind::Redis] {
            let mut profile = ConnectionProfile::new(
                "saved",
                kind,
                Environment::Dev,
                "localhost",
                AuthMethod::Credentials {
                    username: String::new(),
                    secret_key: SecretKey::for_profile(Uuid::nil()),
                },
            );
            let key = SecretKey::for_profile(profile.id);
            profile.auth = AuthMethod::Credentials {
                username: String::new(),
                secret_key: key,
            };
            let mut form = ConnectionFormData::from_profile(&profile);
            assert!(form.existing_secret_key.is_some());
            assert_eq!(form.stored_secret_state, StoredSecretState::Unknown);
            assert!(
                form.has_stored_secret(),
                "{kind:?}: an unchecked key is treated as present"
            );
            assert_eq!(form.secret_placeholder(), "•••• (unchanged)");

            // Until the probe confirms the entry is missing, a username can keep relying on it.
            form.username = "app".to_string();
            assert!(
                form.to_profile().is_ok(),
                "{kind:?}: unknown counts as stored"
            );
            form.username.clear();

            form.stored_secret_state = StoredSecretState::Absent;
            assert!(!form.has_stored_secret(), "{kind:?}");
            assert_eq!(form.secret_placeholder(), "Optional password", "{kind:?}");
            form.clear_stored_secret = true;
            assert!(!form.clears_stored_secret(), "{kind:?}");

            // Keeping the username empty saves a passwordless profile.
            let (saved, secret) = form.to_profile().expect("passwordless edit");
            assert_eq!(secret, None, "{kind:?}");
            assert_eq!(saved.kind, kind);
            assert_eq!(saved.auth.secret_key(), form.existing_secret_key.as_ref());

            // Adding a username without a password is rejected when no secret is stored.
            form.username = "app".to_string();
            assert_eq!(form.secret_placeholder(), "Password or token", "{kind:?}");
            let errors = form.to_profile().unwrap_err();
            assert!(
                errors.iter().any(|error| error.field == FormField::Secret),
                "{kind:?}: {errors:?}"
            );

            form.set_secret("typed");
            let (_, secret) = form.to_profile().expect("username with password");
            assert_eq!(secret.as_deref(), Some("typed"), "{kind:?}");
        }
    }

    #[test]
    fn mongodb_allows_an_empty_password_only_without_a_username() {
        let mut form = ConnectionFormData::for_kind(ServiceKind::MongoDb);
        form.name = "mongo".to_string();
        form.host = "mongo.internal".to_string();
        form.username = String::new();
        form.secret = String::new();

        assert!(form.password_is_optional());
        let (profile, secret) = form.to_profile().expect("unauthenticated mongo form");
        assert_eq!(secret, None);
        assert_eq!(profile.kind, ServiceKind::MongoDb);

        form.username = "app".to_string();
        assert!(!form.password_is_optional());
        let errors = form.to_profile().unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == FormField::Secret),
            "{errors:?}"
        );

        form.username = "   ".to_string();
        assert!(form.to_profile().is_ok());

        form.username = "app".to_string();
        form.secret = "secret".to_string();
        let (_, secret) = form.to_profile().expect("authenticated mongo form");
        assert_eq!(secret.as_deref(), Some("secret"));
    }

    #[test]
    fn elasticsearch_needs_an_api_key_but_can_connect_without_sign_in() {
        let mut form = ConnectionFormData::for_kind(ServiceKind::Elasticsearch);
        form.name = "search".to_string();
        form.host = "search.internal".to_string();
        assert!(form.to_profile().is_ok(), "security can be disabled");

        form.auth_kind = AuthKind::ApiToken;
        assert!(form.to_profile().is_err(), "an API key cannot be empty");
        form.set_secret("encoded-key");
        let (_, secret) = form.to_profile().expect("API key form");
        assert_eq!(secret.as_deref(), Some("encoded-key"));

        form.username = "left over from password sign-in".to_string();
        let (profile, _) = form.to_profile().expect("API key form");
        assert!(matches!(
            profile.auth,
            AuthMethod::ApiToken { username: None, .. }
        ));

        form.host = "https://search.internal/?api_key=abc".to_string();
        let errors = form.to_profile().unwrap_err();
        assert_eq!(
            errors[0].field,
            FormField::Host,
            "the form shows the reason"
        );
    }

    #[test]
    fn switching_the_sign_in_method_never_reuses_the_stored_secret() {
        for (saved, chosen) in [
            (AuthKind::Credentials, AuthKind::ApiToken),
            (AuthKind::ApiToken, AuthKind::Credentials),
        ] {
            let mut form = ConnectionFormData::for_kind(ServiceKind::Elasticsearch);
            form.name = "search".to_string();
            form.host = "search.internal".to_string();
            form.username = "elastic".to_string();
            form.auth_kind = saved;
            form.set_secret("first");
            let (profile, _) = form.to_profile().expect("saved form");

            let mut edit = ConnectionFormData::from_profile(&profile);
            edit.stored_secret_state = StoredSecretState::Present;
            assert!(
                edit.to_profile().is_ok(),
                "the same method keeps its secret"
            );

            edit.auth_kind = chosen;
            edit.username = "elastic".to_string();
            assert_eq!(edit.secret_placeholder(), "Password or token");
            let errors = edit.to_profile().unwrap_err();
            assert_eq!(errors[0].field, FormField::Secret);
            edit.set_secret("second");
            assert!(edit.to_profile().is_ok());

            if chosen == AuthKind::Credentials {
                edit.set_secret("");
                edit.username = String::new();
                let (_, changes) = edit.to_profile_with_secret_changes().expect("no sign-in");
                assert!(
                    matches!(changes.primary, SecretChange::Clear),
                    "the unused key does not stay in the keyring"
                );
            }
        }
    }

    #[test]
    fn clearing_a_mongodb_password_with_a_username_is_rejected() {
        let mut profile = ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            "mongo.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        let key = SecretKey::for_profile(profile.id);
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: key,
        };
        let mut form = ConnectionFormData::from_profile(&profile);
        form.clear_stored_secret = true;

        let errors = form.to_profile().unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == FormField::Secret),
            "{errors:?}"
        );
    }

    #[test]
    fn other_services_still_require_a_secret() {
        for kind in [
            ServiceKind::Postgres,
            ServiceKind::Mssql,
            ServiceKind::MySql,
            ServiceKind::RabbitMq,
            ServiceKind::Minio,
            ServiceKind::Jenkins,
        ] {
            let mut form = ConnectionFormData::for_kind(kind);
            form.name = "service".to_string();
            form.host = "localhost".to_string();
            form.username = "app".to_string();
            form.secret = String::new();

            assert!(!form.password_is_optional(), "{kind:?}");
            let errors = form
                .to_profile()
                .expect_err("a password or token must be required");
            assert!(
                errors.iter().any(|error| error.field == FormField::Secret),
                "{kind:?}: {errors:?}"
            );
        }
    }

    #[test]
    fn database_is_only_kept_for_sql_services() {
        let mut form = valid_form();
        form.database = "appdb".to_string();
        let (profile, _) = form.to_profile().expect("postgres form");
        assert_eq!(profile.database.as_deref(), Some("appdb"));

        form.set_kind(ServiceKind::Redis);
        form.username = "app".to_string();
        let (profile, _) = form.to_profile().expect("redis form");
        assert_eq!(profile.database, None);
    }

    #[test]
    fn kubernetes_default_namespace_maps_to_the_database_field() {
        let mut form = ConnectionFormData::new();
        form.name = "prod-cluster".to_string();
        form.host = String::new();
        form.set_kind(ServiceKind::Kubernetes);
        form.kube_context = "prod".to_string();
        form.database = "payments".to_string();

        let (profile, secret) = form.to_profile().expect("kubernetes form");
        assert_eq!(secret, None);
        assert_eq!(profile.kind, ServiceKind::Kubernetes);
        assert_eq!(profile.database.as_deref(), Some("payments"));
        assert!(matches!(
            profile.auth,
            AuthMethod::Kubeconfig {
                path: None,
                ref context
            } if context == "prod"
        ));
    }

    #[test]
    fn edit_form_preserves_visible_databases_until_the_kind_changes() {
        let mut form = edit_form();
        form.visible_databases = Some(vec!["analytics".to_string()]);
        let (profile, _) = form.to_profile().expect("edit saves the whitelist");

        let round_trip = ConnectionFormData::from_profile(&profile);
        assert_eq!(
            round_trip.visible_databases,
            Some(vec!["analytics".to_string()])
        );
        let (rebuilt, _) = round_trip.to_profile().expect("rebuilt profile");
        assert_eq!(
            rebuilt.visible_databases,
            Some(vec!["analytics".to_string()]),
            "editing another field must never wipe the database whitelist"
        );

        let mut changed = ConnectionFormData::from_profile(&rebuilt);
        changed.set_kind(ServiceKind::Mssql);
        assert_eq!(
            changed.visible_databases, None,
            "changing the service kind clears a stale database whitelist"
        );
    }

    #[test]
    fn tls_mode_is_preserved_in_the_profile() {
        let mut form = valid_form();
        assert_eq!(form.tls, TlsMode::Prefer);

        form.tls = TlsMode::VerifyFull;
        let (profile, _) = form.to_profile().expect("tls form");
        assert_eq!(profile.tls, TlsMode::VerifyFull);

        let edit = ConnectionFormData::from_profile(&profile);
        assert_eq!(edit.tls, TlsMode::VerifyFull);
    }

    #[test]
    fn edit_preserves_the_existing_ssh_tunnel() {
        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::Postgres,
            Environment::Dev,
            "db.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        let ssh = SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "ops".to_string(),
            auth: SshAuth::Agent,
        };
        profile.ssh = Some(ssh.clone());
        profile.dial_addr = Some("127.0.0.1:54321".parse().expect("loopback"));

        let form = ConnectionFormData::from_profile(&profile);
        let (edited, secret) = form.to_profile().expect("edit form");

        assert_eq!(
            edited.ssh,
            Some(ssh),
            "editing must not wipe the SSH tunnel"
        );
        assert_eq!(edited.dial_addr, None);
        assert_eq!(secret, None);
    }

    #[test]
    fn editing_a_profile_keeps_its_stored_ssh_password() {
        let store = Arc::new(InMemoryProfileStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let service = ProfileService::new(store, secrets.clone());

        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::Postgres,
            Environment::Dev,
            "db.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        let primary_key = SecretKey::for_profile(profile.id);
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: primary_key.clone(),
        };
        let ssh_key = SecretKey::for_ssh_password(profile.id);
        profile.ssh = Some(SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "ops".to_string(),
            auth: SshAuth::Password {
                secret_key: ssh_key.clone(),
            },
        });
        service
            .save_with_secrets(
                profile.clone(),
                ProfileSecretChanges {
                    primary: SecretChange::Set("db-secret".to_string()),
                    ssh: SecretChange::Set("ssh-secret".to_string()),
                },
            )
            .expect("initial save");

        let mut form = ConnectionFormData::from_profile(&profile);
        form.name = "primary-edited".to_string();
        form.tls = TlsMode::Require;
        let (edited, new_secret) = form.to_profile().expect("edit form");
        assert_eq!(new_secret, None);

        service
            .save_with_secret_removal(edited, new_secret, false)
            .expect("edit save");

        assert_eq!(
            secrets.get(&ssh_key).unwrap().as_deref(),
            Some("ssh-secret"),
            "editing the profile must preserve the SSH tunnel password"
        );
        assert_eq!(
            secrets.get(&primary_key).unwrap().as_deref(),
            Some("db-secret")
        );
        let saved = service.list().expect("list profiles");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "primary-edited");
        assert_eq!(saved[0].ssh, profile.ssh);
    }

    #[test]
    fn color_roundtrips_and_edit_preserves_color_and_kind() {
        let mut form = edit_form();
        assert_eq!(form.kind, ServiceKind::Postgres);
        assert_eq!(form.color, None);

        form.color = Some(ConnectionColor::Amber);
        let (profile, _) = form.to_profile().expect("colored edit form");
        assert_eq!(profile.color, Some(ConnectionColor::Amber));
        assert_eq!(profile.kind, ServiceKind::Postgres);

        let edit = ConnectionFormData::from_profile(&profile);
        assert_eq!(edit.color, Some(ConnectionColor::Amber));
        assert_eq!(edit.kind, ServiceKind::Postgres);
        let (rebuilt, _) = edit.to_profile().expect("rebuilt edit form");
        assert_eq!(rebuilt.color, Some(ConnectionColor::Amber));
        assert_eq!(rebuilt.kind, profile.kind);

        let mut new_mssql = ConnectionFormData::for_kind(ServiceKind::Mssql);
        assert_eq!(new_mssql.kind, ServiceKind::Mssql);
        assert_eq!(new_mssql.color, None);
        new_mssql.name = "sql".to_string();
        new_mssql.host = "sql.internal".to_string();
        new_mssql.username = "app".to_string();
        new_mssql.secret = "secret".to_string();
        new_mssql.color = Some(ConnectionColor::Teal);
        let (created, _) = new_mssql.to_profile().expect("new mssql form");
        assert_eq!(created.kind, ServiceKind::Mssql);
        assert_eq!(created.color, Some(ConnectionColor::Teal));
    }

    #[test]
    fn mongodb_keeps_database_and_auth_source_and_disables_uri_port() {
        let mut form = ConnectionFormData::for_kind(ServiceKind::MongoDb);
        assert_eq!(form.port, "27017");
        assert_eq!(form.auth_kind, AuthKind::Credentials);
        form.name = "mongo".to_string();
        form.host = "mongo.internal".to_string();
        form.username = "app".to_string();
        form.secret = "secret".to_string();
        form.database = "appdb".to_string();
        form.auth_source = "admin".to_string();

        let (profile, _) = form.to_profile().expect("mongo form");
        assert_eq!(profile.kind, ServiceKind::MongoDb);
        assert_eq!(profile.host, "mongo.internal");
        assert_eq!(profile.port, Some(27017));
        assert_eq!(profile.database.as_deref(), Some("appdb"));
        assert_eq!(profile.auth_source.as_deref(), Some("admin"));
        assert!(profile.validate().is_ok());

        form.host = "mongodb+srv://cluster0.example.net/appdb".to_string();
        let (profile, _) = form.to_profile().expect("mongo uri form");
        assert_eq!(profile.port, None);
        assert_eq!(profile.database.as_deref(), Some("appdb"));
        assert_eq!(profile.auth_source.as_deref(), Some("admin"));
        assert!(profile.validate().is_ok());
    }

    #[test]
    fn mongodb_allows_empty_username_and_rejects_uri_userinfo() {
        let mut form = ConnectionFormData::for_kind(ServiceKind::MongoDb);
        form.name = "mongo".to_string();
        form.host = "mongo.internal".to_string();
        form.secret = "secret".to_string();

        let (profile, _) = form.to_profile().expect("mongo allows empty username");
        assert_eq!(profile.auth.kind(), AuthKind::Credentials);
        assert_eq!(profile.port, Some(27017));

        form.host = "mongodb://app:top-secret@mongo.internal/app".to_string();
        let errors = form.to_profile().unwrap_err();
        assert!(
            errors.iter().any(|error| error.field == FormField::Profile),
            "{errors:?}"
        );
        for error in errors {
            assert!(!error.message.contains("top-secret"), "{}", error.message);
            assert!(
                !error.message.contains("mongodb://app:"),
                "{}",
                error.message
            );
        }
    }

    fn valid_ssh_form(kind: ServiceKind) -> ConnectionFormData {
        let mut form = ConnectionFormData::for_kind(kind);
        form.name = "tunneled".to_string();
        form.host = "db.internal".to_string();
        form.username = "app".to_string();
        form.secret = "db-password".to_string();
        form.ssh_enabled = true;
        form.ssh_host = "bastion.internal".to_string();
        form.ssh_port = "2222".to_string();
        form.ssh_username = "ops".to_string();
        form.ssh_auth_kind = SshAuthKind::Password;
        form.ssh_password = "ssh-password".to_string();
        form
    }

    fn has_field_error(form: &ConnectionFormData, field: FormField, needle: &str) -> bool {
        form.to_profile()
            .unwrap_err()
            .iter()
            .any(|error| error.field == field && error.message.contains(needle))
    }

    #[test]
    fn ssh_form_validation_covers_auth_methods_and_host_edge_cases() {
        let form = valid_ssh_form(ServiceKind::Postgres);
        let (profile, changes) = form
            .to_profile_with_secret_changes()
            .expect("valid password tunnel");
        let ssh = profile.ssh.expect("tunnel configured");
        assert_eq!(ssh.host, "bastion.internal");
        assert_eq!(ssh.port, 2222);
        assert_eq!(ssh.username, "ops");
        match ssh.auth {
            SshAuth::Password { secret_key } => {
                assert_eq!(secret_key, SecretKey::for_ssh_password(form.id));
            }
            other => panic!("expected password auth, got {other:?}"),
        }
        assert_eq!(changes.ssh, SecretChange::Set("ssh-password".to_string()));

        let mut missing_host = valid_ssh_form(ServiceKind::Postgres);
        missing_host.ssh_host = "   ".to_string();
        assert!(has_field_error(
            &missing_host,
            FormField::SshHost,
            "SSH host"
        ));

        let mut missing_username = valid_ssh_form(ServiceKind::Postgres);
        missing_username.ssh_username = String::new();
        assert!(has_field_error(
            &missing_username,
            FormField::SshUsername,
            "SSH username"
        ));

        for port in ["0", "65536", "not-a-port", ""] {
            let mut invalid_port = valid_ssh_form(ServiceKind::Postgres);
            invalid_port.ssh_port = port.to_string();
            assert!(
                has_field_error(&invalid_port, FormField::SshPort, "SSH port"),
                "port {port:?} must be rejected"
            );
        }

        let mut missing_password = valid_ssh_form(ServiceKind::MySql);
        missing_password.ssh_password.clear();
        assert!(has_field_error(
            &missing_password,
            FormField::SshSecret,
            "SSH password"
        ));
        missing_password.ssh_password_state = StoredSecretState::Present;
        missing_password.existing_ssh_password_key =
            Some(SecretKey::for_ssh_password(missing_password.id));
        assert!(
            missing_password.to_profile().is_ok(),
            "stored SSH password satisfies validation"
        );
        missing_password.ssh_password_state = StoredSecretState::Absent;
        assert!(has_field_error(
            &missing_password,
            FormField::SshSecret,
            "SSH password"
        ));

        let mut private_key = valid_ssh_form(ServiceKind::Redis);
        private_key.username.clear();
        private_key.secret.clear();
        private_key.ssh_auth_kind = SshAuthKind::PrivateKey;
        private_key.ssh_key_path = "  ".to_string();
        assert!(has_field_error(
            &private_key,
            FormField::SshKeyPath,
            "private key path"
        ));
        private_key.ssh_key_path = "~/.ssh/id_ed25519".to_string();
        private_key.ssh_passphrase = "key-passphrase".to_string();
        let (profile, changes) = private_key
            .to_profile_with_secret_changes()
            .expect("valid private key tunnel");
        match profile.ssh.as_ref().expect("tunnel").auth.clone() {
            SshAuth::PrivateKey {
                path,
                passphrase_secret_key,
            } => {
                assert_eq!(path, "~/.ssh/id_ed25519");
                assert_eq!(
                    passphrase_secret_key,
                    Some(SecretKey::for_ssh_passphrase(private_key.id))
                );
            }
            other => panic!("expected private key auth, got {other:?}"),
        }
        assert_eq!(changes.ssh, SecretChange::Set("key-passphrase".to_string()));

        let mut agent = valid_ssh_form(ServiceKind::Postgres);
        agent.ssh_auth_kind = SshAuthKind::Agent;
        agent.ssh_password.clear();
        agent.ssh_key_path.clear();
        let (profile, changes) = agent
            .to_profile_with_secret_changes()
            .expect("valid agent tunnel");
        assert_eq!(profile.ssh.expect("tunnel").auth, SshAuth::Agent);
        assert_eq!(changes.ssh, SecretChange::Keep);

        let mut unix_socket = valid_ssh_form(ServiceKind::Postgres);
        unix_socket.host = "/var/run/postgresql".to_string();
        assert!(has_field_error(
            &unix_socket,
            FormField::Host,
            "Unix socket"
        ));

        let mut mssql = valid_ssh_form(ServiceKind::Mssql);
        mssql.host = r"sql.internal\SQLEXPRESS".to_string();
        mssql.port = "1433".to_string();
        assert!(mssql.to_profile().is_err(), "instance on 1433 must fail");
        mssql.port.clear();
        assert!(
            mssql.to_profile().is_err(),
            "instance with an empty port must fail"
        );
        mssql.port = "1434".to_string();
        let (profile, _) = mssql.to_profile().expect("explicit non-1433 port");
        assert!(profile.ssh.is_some());
    }

    #[test]
    fn editing_ssh_password_keeps_replaces_and_disables_with_cleanup() {
        let store = Arc::new(InMemoryProfileStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let service = ProfileService::new(store, secrets.clone());

        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::Postgres,
            Environment::Dev,
            "db.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        let primary_key = SecretKey::for_profile(profile.id);
        let ssh_key = SecretKey::for_ssh_password(profile.id);
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: primary_key.clone(),
        };
        profile.ssh = Some(SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "ops".to_string(),
            auth: SshAuth::Password {
                secret_key: ssh_key.clone(),
            },
        });
        service
            .save_with_secrets(
                profile.clone(),
                ProfileSecretChanges {
                    primary: SecretChange::Set("db-secret".to_string()),
                    ssh: SecretChange::Set("ssh-secret".to_string()),
                },
            )
            .expect("initial save");

        let mut form = ConnectionFormData::from_profile(&profile);
        assert!(form.ssh_enabled);
        assert_eq!(form.existing_ssh_password_key, Some(ssh_key.clone()));
        assert_eq!(form.ssh_password_placeholder(), "•••• (unchanged)");
        form.name = "primary-edited".to_string();
        let (edited, changes) = form
            .to_profile_with_secret_changes()
            .expect("keep stored ssh password");
        assert_eq!(changes.primary, SecretChange::Keep);
        assert_eq!(changes.ssh, SecretChange::Keep);
        let saved = service
            .save_with_secrets(edited, changes)
            .expect("save keeping ssh password");
        assert_eq!(saved.name, "primary-edited");
        assert_eq!(
            secrets.get(&ssh_key).unwrap().as_deref(),
            Some("ssh-secret")
        );

        form.set_ssh_password("rotated-ssh");
        let (edited, changes) = form
            .to_profile_with_secret_changes()
            .expect("replace ssh password");
        assert_eq!(changes.ssh, SecretChange::Set("rotated-ssh".to_string()));
        service
            .save_with_secrets(edited, changes)
            .expect("save replaced ssh password");
        assert_eq!(
            secrets.get(&ssh_key).unwrap().as_deref(),
            Some("rotated-ssh")
        );
        assert_eq!(
            secrets.get(&primary_key).unwrap().as_deref(),
            Some("db-secret")
        );

        form.ssh_enabled = false;
        let (edited, changes) = form.to_profile_with_secret_changes().expect("disable ssh");
        assert!(edited.ssh.is_none());
        assert_eq!(changes.ssh, SecretChange::Clear);
        service
            .save_with_secrets(edited, changes)
            .expect("save disabled ssh");
        assert_eq!(
            secrets.get(&ssh_key).unwrap(),
            None,
            "disabling SSH removes the stored SSH password"
        );
        assert_eq!(
            secrets.get(&primary_key).unwrap().as_deref(),
            Some("db-secret")
        );
    }

    #[test]
    fn editing_ssh_passphrase_keeps_replaces_clears_and_switches_with_cleanup() {
        let store = Arc::new(InMemoryProfileStore::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let service = ProfileService::new(store, secrets.clone());

        let mut profile = ConnectionProfile::new(
            "primary",
            ServiceKind::MySql,
            Environment::Dev,
            "db.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        let primary_key = SecretKey::for_profile(profile.id);
        let passphrase_key = SecretKey::for_ssh_passphrase(profile.id);
        profile.auth = AuthMethod::Credentials {
            username: "app".to_string(),
            secret_key: primary_key.clone(),
        };
        profile.ssh = Some(SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "ops".to_string(),
            auth: SshAuth::PrivateKey {
                path: "~/.ssh/id_ed25519".to_string(),
                passphrase_secret_key: Some(passphrase_key.clone()),
            },
        });
        service
            .save_with_secrets(
                profile.clone(),
                ProfileSecretChanges {
                    primary: SecretChange::Set("db-secret".to_string()),
                    ssh: SecretChange::Set("key-passphrase".to_string()),
                },
            )
            .expect("initial save");

        let mut form = ConnectionFormData::from_profile(&profile);
        assert!(form.has_stored_ssh_passphrase());
        assert_eq!(form.ssh_passphrase_placeholder(), "•••• (unchanged)");
        let (edited, changes) = form
            .to_profile_with_secret_changes()
            .expect("keep stored passphrase");
        assert_eq!(changes.ssh, SecretChange::Keep);
        service
            .save_with_secrets(edited, changes)
            .expect("save keeping passphrase");
        assert_eq!(
            secrets.get(&passphrase_key).unwrap().as_deref(),
            Some("key-passphrase")
        );

        form.clear_stored_ssh_passphrase = true;
        assert!(form.clears_stored_ssh_passphrase());
        form.set_ssh_passphrase("new-passphrase");
        assert!(
            !form.clear_stored_ssh_passphrase,
            "typing a new passphrase unchecks clear"
        );
        assert_eq!(
            form.to_profile_with_secret_changes().unwrap().1.ssh,
            SecretChange::Set("new-passphrase".to_string())
        );
        let (edited, changes) = form
            .to_profile_with_secret_changes()
            .expect("replace stored passphrase");
        service
            .save_with_secrets(edited, changes)
            .expect("save replaced passphrase");
        assert_eq!(
            secrets.get(&passphrase_key).unwrap().as_deref(),
            Some("new-passphrase")
        );

        let mut clear_form = ConnectionFormData::from_profile(&profile);
        clear_form.ssh_passphrase_state = StoredSecretState::Present;
        clear_form.clear_stored_ssh_passphrase = true;
        assert!(clear_form.clears_stored_ssh_passphrase());
        let (edited, changes) = clear_form
            .to_profile_with_secret_changes()
            .expect("clear stored passphrase");
        assert_eq!(changes.ssh, SecretChange::Clear);
        match edited.ssh.as_ref().expect("tunnel").auth.clone() {
            SshAuth::PrivateKey {
                passphrase_secret_key,
                ..
            } => assert_eq!(passphrase_secret_key, None),
            other => panic!("expected private key auth, got {other:?}"),
        }
        service
            .save_with_secrets(edited, changes)
            .expect("save cleared passphrase");
        assert_eq!(secrets.get(&passphrase_key).unwrap(), None);

        let mut switch_profile = profile.clone();
        switch_profile.ssh = Some(SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "ops".to_string(),
            auth: SshAuth::PrivateKey {
                path: "~/.ssh/id_ed25519".to_string(),
                passphrase_secret_key: Some(passphrase_key.clone()),
            },
        });
        service
            .save_with_secrets(
                switch_profile.clone(),
                ProfileSecretChanges {
                    primary: SecretChange::Keep,
                    ssh: SecretChange::Set("switch-passphrase".to_string()),
                },
            )
            .expect("seed passphrase for switch");
        let mut switch_form = ConnectionFormData::from_profile(&switch_profile);
        switch_form.set_ssh_auth_kind(SshAuthKind::Agent);
        let (edited, changes) = switch_form
            .to_profile_with_secret_changes()
            .expect("switch to agent");
        assert_eq!(edited.ssh.as_ref().expect("tunnel").auth, SshAuth::Agent);
        assert_eq!(changes.ssh, SecretChange::Clear);
        service
            .save_with_secrets(edited, changes)
            .expect("save switch to agent");
        assert_eq!(
            secrets.get(&passphrase_key).unwrap(),
            None,
            "switching auth method removes the orphaned passphrase"
        );
        assert_eq!(
            secrets.get(&primary_key).unwrap().as_deref(),
            Some("db-secret")
        );
    }

    #[test]
    fn test_secret_store_overlays_primary_ssh_secret_and_hidden_entries() {
        let base = Arc::new(InMemorySecretStore::new());
        base.set(&SecretKey::for_profile(Uuid::nil()), "stored-primary")
            .unwrap();
        let profile_id = Uuid::new_v4();
        let primary_key = SecretKey::for_profile(profile_id);
        let ssh_key = SecretKey::for_ssh_password(profile_id);
        base.set(&primary_key, "stored-primary").unwrap();
        base.set(&ssh_key, "stored-ssh").unwrap();
        let profile = ConnectionProfile {
            id: profile_id,
            name: "tunneled".to_string(),
            kind: ServiceKind::Postgres,
            environment: Environment::Dev,
            read_only: false,
            host: "db.internal".to_string(),
            port: Some(5432),
            database: None,
            auth_source: None,
            visible_databases: None,
            auth: AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: primary_key.clone(),
            },
            tls: TlsMode::Prefer,
            tags: Vec::new(),
            color: None,
            ssh: Some(SshTunnel {
                host: "bastion.internal".to_string(),
                port: 22,
                username: "ops".to_string(),
                auth: SshAuth::Password {
                    secret_key: ssh_key.clone(),
                },
            }),
            dial_addr: None,
        };

        let overlay = test_secret_store(
            base.clone(),
            &profile,
            &ProfileSecretChanges {
                primary: SecretChange::Clear,
                ssh: SecretChange::Set("typed-ssh".to_string()),
            },
        );
        assert_eq!(overlay.get(&primary_key).unwrap(), None);
        assert_eq!(overlay.get(&ssh_key).unwrap().as_deref(), Some("typed-ssh"));
        assert_eq!(
            base.get(&ssh_key).unwrap().as_deref(),
            Some("stored-ssh"),
            "the overlay must not mutate persisted secrets"
        );
    }

    #[test]
    fn debug_output_redacts_secret_material() {
        let mut form = valid_ssh_form(ServiceKind::Postgres);
        form.secret = "db-plaintext-secret".to_string();
        form.ssh_password = "ssh-plaintext-password".to_string();
        form.ssh_passphrase = "plaintext-passphrase".to_string();

        let debug = format!("{form:?}");
        for secret in [
            "db-plaintext-secret",
            "ssh-plaintext-password",
            "plaintext-passphrase",
        ] {
            assert!(!debug.contains(secret), "debug leaked {secret}: {debug}");
        }
        assert!(debug.contains(r#"secret: "[REDACTED]""#), "{debug}");
        assert!(debug.contains(r#"ssh_password: "[REDACTED]""#), "{debug}");
        assert!(debug.contains(r#"ssh_passphrase: "[REDACTED]""#), "{debug}");

        let empty = ConnectionFormData::new();
        let debug = format!("{empty:?}");
        assert!(debug.contains(r#"secret: """#), "{debug}");
        assert!(debug.contains(r#"ssh_password: """#), "{debug}");
        assert!(debug.contains(r#"ssh_passphrase: """#), "{debug}");
    }

    fn install_dialog_services(cx: &mut TestAppContext, factory: Option<Arc<dyn ProviderFactory>>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
            let profiles = Arc::new(ProfileService::new(
                Arc::new(InMemoryProfileStore::new()),
                secrets.clone(),
            ));
            let providers = ProviderRegistry::new();
            if let Some(factory) = factory {
                providers.register(factory);
            }
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles,
                secrets,
                providers: Arc::new(providers),
                ai: Arc::new(TestAiAssistant::new()),
                startup_warning: None,
                ssh_host_keys: AppServices::noop_ssh_host_keys(),
            });
        });
        cx.executor().allow_parking();
    }

    fn build_dialog_window(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
        factory: Option<Arc<dyn ProviderFactory>>,
    ) -> (Entity<ConnectionDialogView>, &mut VisualTestContext) {
        install_dialog_services(cx, factory);
        let captured: Rc<RefCell<Option<Entity<ConnectionDialogView>>>> =
            Rc::new(RefCell::new(None));
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let view = cx.new(|cx| {
                ConnectionDialogView::new(Some(profile.clone()), None, profiles.clone(), window, cx)
            });
            *capture.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        vcx.simulate_resize(size(px(900.), px(1200.)));
        let view = captured
            .borrow_mut()
            .take()
            .expect("window builds the connection dialog view");
        (view, vcx)
    }

    fn render_dialog(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        for _ in 0..3 {
            vcx.update(|window, cx| window.render_frame(cx));
            vcx.run_until_parked();
        }
    }

    fn settle(vcx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            vcx.run_until_parked();
            if ready(vcx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        vcx.run_until_parked();
        assert!(ready(vcx), "timed out waiting for the dialog condition");
    }

    fn emit_input_change(
        view: &Entity<ConnectionDialogView>,
        vcx: &mut VisualTestContext,
        pick: fn(&ConnectionInputs) -> &Entity<InputState>,
        value: &str,
    ) {
        let input = view.read_with(vcx, |view, _| pick(&view.inputs).clone());
        vcx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.set_value(value, window, cx);
                cx.emit(InputEvent::Change);
            });
        });
        vcx.run_until_parked();
    }

    fn set_host_key_prompt(
        view: &Entity<ConnectionDialogView>,
        vcx: &mut VisualTestContext,
        key: &SshHostKey,
        generation: u64,
    ) {
        vcx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.test_generation = generation;
                view.test_state = TestState::HostKeyUnknown(Box::new(key.clone()));
                cx.notify();
            });
        });
    }

    fn test_host_key() -> SshHostKey {
        SshHostKey {
            host: "bastion.internal".to_string(),
            port: 2222,
            algorithm: "ssh-ed25519".to_string(),
            fingerprint_sha256: "SHA256:test".to_string(),
            public_key_openssh: "ssh-ed25519 AAAA".to_string(),
        }
    }

    #[gpui_kit::test]
    fn ssh_and_connection_edits_clear_a_pending_host_key_prompt(cx: &mut TestAppContext) {
        let (view, vcx) = build_dialog_window(cx, edit_profile(), None);
        let key = test_host_key();

        let input_edits: Vec<fn(&ConnectionInputs) -> &Entity<InputState>> = vec![
            |inputs| &inputs.ssh_host,
            |inputs| &inputs.ssh_port,
            |inputs| &inputs.ssh_username,
            |inputs| &inputs.ssh_password,
            |inputs| &inputs.ssh_key_path,
            |inputs| &inputs.ssh_passphrase,
            |inputs| &inputs.host,
            |inputs| &inputs.port,
        ];
        for (index, pick) in input_edits.into_iter().enumerate() {
            let generation = 10 + index as u64;
            set_host_key_prompt(&view, vcx, &key, generation);
            emit_input_change(&view, vcx, pick, &format!("edited-{index}"));
            let (state, new_generation) = view.read_with(vcx, |view, _| {
                (view.test_state.clone(), view.test_generation)
            });
            assert!(
                matches!(state, TestState::Idle),
                "input edit {index} must clear the pending host key prompt"
            );
            assert!(new_generation > generation);
        }

        set_host_key_prompt(&view, vcx, &key, 30);
        vcx.update(|_, cx| {
            view.update(cx, |view, cx| view.select_ssh_enabled(false, cx));
        });
        assert!(matches!(
            view.read_with(vcx, |view, _| view.test_state.clone()),
            TestState::Idle
        ));
        assert!(view.read_with(vcx, |view, _| view.test_generation) > 30);

        set_host_key_prompt(&view, vcx, &key, 31);
        vcx.update(|_, cx| {
            view.update(cx, |view, cx| {
                view.select_ssh_auth_kind(SshAuthKind::PrivateKey, cx)
            });
        });
        assert!(matches!(
            view.read_with(vcx, |view, _| view.test_state.clone()),
            TestState::Idle
        ));
        assert!(view.read_with(vcx, |view, _| view.test_generation) > 31);

        set_host_key_prompt(&view, vcx, &key, 32);
        vcx.update(|_, cx| {
            view.update(cx, |view, cx| view.select_auth_kind(AuthKind::ApiToken, cx));
        });
        assert!(matches!(
            view.read_with(vcx, |view, _| view.test_state.clone()),
            TestState::Idle
        ));
        assert!(view.read_with(vcx, |view, _| view.test_generation) > 32);
    }

    struct GatedHostKeyFactory {
        gate: Arc<Semaphore>,
        completed: Arc<AtomicUsize>,
        host_key: SshHostKey,
    }

    #[async_trait]
    impl ProviderFactory for GatedHostKeyFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            _profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            let permit = self
                .gate
                .acquire()
                .await
                .map_err(|err| CoreError::Internal(err.to_string()))?;
            permit.forget();
            self.completed.fetch_add(1, Ordering::SeqCst);
            Err(CoreError::SshHostKeyUnknown(Box::new(
                self.host_key.clone(),
            )))
        }
    }

    #[gpui_kit::test]
    fn stale_test_results_are_ignored_after_edits(cx: &mut TestAppContext) {
        let gate = Arc::new(Semaphore::new(0));
        let completed = Arc::new(AtomicUsize::new(0));
        let key = test_host_key();
        let factory = Arc::new(GatedHostKeyFactory {
            gate: gate.clone(),
            completed: completed.clone(),
            host_key: key.clone(),
        });
        let (view, vcx) = build_dialog_window(cx, edit_profile(), Some(factory));
        render_dialog(vcx);
        emit_input_change(&view, vcx, |inputs| &inputs.secret, "hunter2");

        vcx.update(|window, cx| {
            view.update(cx, |view, cx| view.test_connection(window, cx));
        });
        vcx.run_until_parked();
        let first_generation = view.read_with(vcx, |view, _| view.test_generation);
        assert!(matches!(
            view.read_with(vcx, |view, _| view.test_state.clone()),
            TestState::Testing
        ));

        emit_input_change(
            &view,
            vcx,
            |inputs| &inputs.ssh_host,
            "other-bastion.internal",
        );
        let edited_generation = view.read_with(vcx, |view, _| view.test_generation);
        assert!(edited_generation > first_generation);
        assert!(matches!(
            view.read_with(vcx, |view, _| view.test_state.clone()),
            TestState::Idle
        ));

        gate.add_permits(1);
        settle(vcx, |_| completed.load(Ordering::SeqCst) == 1);
        render_dialog(vcx);
        assert!(
            matches!(
                view.read_with(vcx, |view, _| view.test_state.clone()),
                TestState::Idle
            ),
            "a result from before the edit must not restore the host key prompt"
        );
        assert_eq!(
            view.read_with(vcx, |view, _| view.test_generation),
            edited_generation
        );

        gate.add_permits(1);
        vcx.update(|window, cx| {
            view.update(cx, |view, cx| view.test_connection(window, cx));
        });
        settle(vcx, |vcx| {
            matches!(
                view.read_with(vcx, |view, _| view.test_state.clone()),
                TestState::HostKeyUnknown(_)
            )
        });
        match view.read_with(vcx, |view, _| view.test_state.clone()) {
            TestState::HostKeyUnknown(found) => assert_eq!(*found, key),
            other => panic!("expected HostKeyUnknown, got {other:?}"),
        }
    }
}
