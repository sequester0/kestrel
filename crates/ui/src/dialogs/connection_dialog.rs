//! Add/edit connection dialog.
//!
//! The form *logic* lives in [`ConnectionFormData`], which has no window or entity dependency so
//! it can be unit-tested headlessly. The view below only binds those fields to GPUI widgets.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogClose, DialogId};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::mongo_uri;
use kestrel_core::{
    AuthKind, AuthMethod, ConnectionColor, ConnectionProfile, Environment, OverlaySecretStore,
    ProfileField, ProviderRegistry, SecretKey, SecretStore, ServiceKind, TlsMode,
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

/// Pure, window-independent state of the add/edit form.
#[derive(Debug, Clone)]
pub struct ConnectionFormData {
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
    /// Free-form tags preserved from the edited profile.
    pub tags: Vec<String>,
    /// Explorer database visibility preserved from the edited profile.
    pub visible_databases: Option<Vec<String>>,
    /// Optional accent color chosen for the connection.
    pub color: Option<ConnectionColor>,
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
            tags: Vec::new(),
            visible_databases: None,
            color: None,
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
            tags: profile.tags.clone(),
            visible_databases: profile.visible_databases.clone(),
            color: profile.color,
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

        self.kind = kind;
        // A database whitelist belongs to one service kind; switching kinds invalidates it.
        self.visible_databases = None;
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

    /// Validates the form and builds the profile plus the optional new secret.
    ///
    /// An empty secret in edit mode is reported as `None`, which keeps the existing keyring entry
    /// untouched. The returned profile has never had a secret read into it.
    pub fn to_profile(&self) -> Result<(ConnectionProfile, Option<String>), Vec<FieldError>> {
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

        let uses_secret = matches!(self.auth_kind, AuthKind::Credentials | AuthKind::ApiToken);
        // A stored secret may only satisfy the requirement if this profile already had one. An
        // edit form whose profile used Windows authentication or kubeconfig has no secret to fall
        // back to, so switching it to a secret-backed method requires typing one.
        if uses_secret && self.existing_secret_key.is_none() && self.secret.is_empty() {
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

        if !errors.is_empty() {
            return Err(errors);
        }

        let secret_key = self
            .existing_secret_key
            .clone()
            .unwrap_or_else(|| SecretKey::for_profile(self.id));

        let auth = match self.auth_kind {
            AuthKind::WindowsAuth => AuthMethod::WindowsAuth,
            AuthKind::Kubeconfig => AuthMethod::Kubeconfig {
                path: non_empty(&self.kubeconfig_path),
                context: self.kube_context.trim().to_string(),
            },
            AuthKind::ApiToken => AuthMethod::ApiToken {
                username: non_empty(username),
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

        let profile = ConnectionProfile {
            id: self.id,
            name: name.to_string(),
            kind: self.kind,
            environment: self.environment,
            read_only: self.read_only,
            host: host.to_string(),
            port,
            database,
            auth_source,
            auth,
            tls: self.tls,
            tags: self.tags.clone(),
            visible_databases: self.visible_databases.clone(),
            color: self.color,
        };

        if let Err(err) = profile.validate() {
            return Err(vec![FieldError::new(FormField::Profile, err.to_string())]);
        }

        let new_secret = uses_secret
            .then(|| self.secret.clone())
            .filter(|secret| !secret.is_empty());

        Ok((profile, new_secret))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum TestState {
    #[default]
    Idle,
    Testing,
    Passed(String),
    Failed(String),
}

struct ConnectionInputs {
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
    auth_source: Entity<InputState>,
    username: Entity<InputState>,
    secret: Entity<InputState>,
    kubeconfig_path: Entity<InputState>,
    kube_context: Entity<InputState>,
}

impl ConnectionInputs {
    fn new(
        form: &ConnectionFormData,
        window: &mut Window,
        cx: &mut Context<ConnectionDialogView>,
    ) -> Self {
        let secret_placeholder = if form.is_edit {
            "•••• (unchanged)"
        } else {
            "Password or token"
        };
        let host_placeholder = if form.kind == ServiceKind::MongoDb {
            "hostname or mongodb+srv://…"
        } else {
            "Host or URL"
        };

        Self {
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
        ];
        for (input, field) in field_inputs {
            this._subscriptions.push(cx.subscribe(
                &input,
                move |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.clear_field_error(field, cx);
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
            self.form.secret = password.clone();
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
        cx.notify();
    }

    /// Selects the TLS enforcement mode.
    fn select_tls_mode(&mut self, tls: TlsMode, cx: &mut Context<Self>) {
        self.form.tls = tls;
        cx.notify();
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
        self.form.name = self.inputs.name.read(cx).value().to_string();
        self.form.host = self.inputs.host.read(cx).value().to_string();
        self.form.port = self.inputs.port.read(cx).value().to_string();
        self.form.database = self.inputs.database.read(cx).value().to_string();
        self.form.auth_source = self.inputs.auth_source.read(cx).value().to_string();
        self.form.username = self.inputs.username.read(cx).value().to_string();
        self.form.secret = self.inputs.secret.read(cx).value().to_string();
        self.form.kubeconfig_path = self.inputs.kubeconfig_path.read(cx).value().to_string();
        self.form.kube_context = self.inputs.kube_context.read(cx).value().to_string();
    }

    fn select_environment(&mut self, environment: Environment, cx: &mut Context<Self>) {
        self.form.set_environment(environment);
        self.clear_field_error(FormField::Confirmation, cx);
        cx.notify();
    }

    fn select_auth_kind(&mut self, auth_kind: AuthKind, cx: &mut Context<Self>) {
        self.form.auth_kind = auth_kind;
        self.clear_field_error(FormField::Profile, cx);
        self.refresh_kube_contexts(cx);
        cx.notify();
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

        let (profile, secret) = match self.form.to_profile() {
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
        let task = self
            .profiles
            .update(cx, |model, cx| model.save(profile, secret, cx));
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

        if !self.providers.supports(self.form.kind) {
            self.test_state = TestState::Failed(format!(
                "No provider is registered for {} yet.",
                self.form.kind.label()
            ));
            cx.notify();
            return;
        }

        let (profile, secret) = match self.form.to_profile() {
            Ok(values) => values,
            Err(errors) => {
                self.errors = errors;
                self.test_state = TestState::Idle;
                cx.notify();
                return;
            }
        };

        let providers = self.providers.clone();
        // A secret typed into the form has not been saved yet, so overlay it on the persisted
        // secret backend for this test only.
        let secrets: Arc<dyn SecretStore> = match (secret, profile.auth.secret_key().cloned()) {
            (Some(secret), Some(key)) => Arc::new(OverlaySecretStore::with_secret(
                self.secrets.clone(),
                key,
                secret,
            )),
            _ => self.secrets.clone(),
        };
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
                this.test_state = match result {
                    Ok(()) => TestState::Passed("Connection test succeeded.".to_string()),
                    Err(err) => TestState::Failed(format!("Connection test failed: {err}")),
                };
                cx.notify();
            });
        })
        .detach();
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
        ServiceKind::Redis => "Redis · Key-Value Store",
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
        TestState::Failed(_) => None,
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
        for auth in kind.supported_auth() {
            auth_row = auth_row.child(
                Button::new(format!("auth-{}", auth.label()))
                    .label(auth.label())
                    .small()
                    .rounded(px(12.))
                    .when(auth_kind == *auth, |this| this.primary())
                    .when(auth_kind != *auth, |this| this.outline())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_auth_kind(*auth, cx);
                    })),
            );
        }

        let mut tls_row = h_flex().flex_wrap().items_center().gap_2();
        for tls in TlsMode::ALL {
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
            AuthKind::Credentials => h_flex()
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
                    "Password",
                    Input::new(&self.inputs.secret).w_full().mask_toggle(),
                    self.error_for(FormField::Secret),
                    cx,
                )))
                .into_any_element(),
            AuthKind::ApiToken => v_flex()
                .gap_3()
                .w_full()
                .min_w_0()
                .child(labeled(
                    "Username (optional)",
                    Input::new(&self.inputs.username).w_full(),
                    self.error_for(FormField::Username),
                    cx,
                ))
                .child(labeled(
                    "Token",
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
                    if kind == ServiceKind::Kubernetes {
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
            let tls_hint = if kind == ServiceKind::MongoDb {
                "Prefer uses verified TLS for mongodb+srv:// URIs and plaintext for plain \
                 hosts. Require encrypts the connection; Verify Full also checks the \
                 certificate chain and host name."
            } else {
                "Require encrypts the connection; Verify Full also checks the \
                 certificate chain and host name."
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

        let mut auth_children =
            vec![
                v_flex()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(section_label("Authentication", cx))
                    .child(auth_row)
                    .child(auth_fields)
                    .when(is_edit, |this| {
                        this.child(div().text_xs().text_color(theme.muted_foreground).child(
                            "Leave the password/token field empty to keep the stored secret.",
                        ))
                    })
                    .into_any_element(),
                safety_row,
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

    let dialog_id =
        window.open_dialog(cx, move |dialog, _window, cx| {
            let save_view = dialog_view.clone();
            let test_view = dialog_view.clone();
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
                    .child(div().w(px(84.)).h(px(32.)).flex_none().child(
                        DialogClose::new().trigger(|button| button.label("Cancel").w_full()),
                    ))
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
                        .when_some(test_error, |this, message| {
                            this.child(
                                h_flex()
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
                                    .child(div().flex_1().min_w_0().child(message)),
                            )
                        })
                        .child(footer_row),
                )
        });

    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
}

#[cfg(test)]
mod tests {
    use super::{ConnectionFormData, FormField};
    use kestrel_core::{
        AuthKind, AuthMethod, ConnectionColor, ConnectionProfile, Environment, SecretKey,
        ServiceKind, TlsMode,
    };
    use uuid::Uuid;

    fn valid_form() -> ConnectionFormData {
        let mut form = ConnectionFormData::new();
        form.name = "primary".to_string();
        form.host = "localhost".to_string();
        form.username = "app".to_string();
        form.secret = "hunter2".to_string();
        form
    }

    fn edit_form() -> ConnectionFormData {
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
        ConnectionFormData::from_profile(&profile)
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
                | ServiceKind::MongoDb => AuthKind::Credentials,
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
}
