//! Role creation, modification and read-only inspection dialog.
//!
//! The form logic lives in [`RoleFormData`], a pure, window-independent struct so validation,
//! diffing, warnings and SQL preview can be unit-tested headlessly. The GPUI view below binds
//! those fields to widgets, loads role details per database and applies changes through the
//! session's [`SqlAdminProvider`](kestrel_core::SqlAdminProvider).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::dialog::{DialogClose, DialogFooter, DialogId};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, StyledExt as _, Theme, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AdminObjectKind, ConnectionProfile, CoreError, Dialect, GrantTarget, PasswordSql, Privilege,
    RoleAttributes, RoleChange, RoleDetails, RoleFieldError, RoleSpec, SecretText,
    normalize_valid_until, role_change_sql, role_script, validate_role_change,
};
use uuid::Uuid;

use crate::connections::{
    CatalogScope, ConnectionEvent, ConnectionManager, ConnectionStatus, Loadable,
};
use crate::dialogs::prod_query_confirm_dialog::open_prod_query_confirm_dialog;
use crate::env_style;
use crate::icons::Lucide;
use crate::runtime;
use crate::state::ProfilesModel;
use crate::syntax::highlight_text;

/// Server version assumed when creating a role and no existing version is available.
const CREATE_SERVER_VERSION: u32 = 170_000;

/// Redacted SQL preview for a frozen role change.
fn redacted_change_sql(change: &RoleChange) -> String {
    match role_change_sql(change, PasswordSql::Redacted) {
        Ok(statements) if !statements.is_empty() => statements
            .iter()
            .map(|statement| format!("{statement};"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => "-- No changes".to_string(),
    }
}

fn trimmed_non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn normalized_comment(comment: Option<&str>) -> Option<String> {
    comment.and_then(trimmed_non_empty)
}

/// Grants as displayed/edited in the dialog: every non-ownership privilege, including locked
/// (inherited) ones so they can be rendered as non-toggleable chips.
fn editable_grants(details: &RoleDetails) -> BTreeMap<GrantTarget, BTreeSet<Privilege>> {
    let mut result = BTreeMap::new();
    for (target, privileges) in &details.grants {
        let set: BTreeSet<Privilege> = privileges
            .iter()
            .filter(|(_, existing)| !existing.via_ownership)
            .map(|(privilege, _)| *privilege)
            .collect();
        if !set.is_empty() {
            result.insert(target.clone(), set);
        }
    }
    result
}

/// Grants that can actually be changed by this dialog: direct privileges only, ignoring
/// ownership-derived and inherited/locked privileges.
fn comparable_grants(
    grants: &BTreeMap<GrantTarget, BTreeSet<Privilege>>,
    original: Option<&RoleDetails>,
) -> BTreeMap<GrantTarget, BTreeSet<Privilege>> {
    let mut result = BTreeMap::new();
    for (target, privileges) in grants {
        let set: BTreeSet<Privilege> = privileges
            .iter()
            .copied()
            .filter(|privilege| {
                !original.is_some_and(|details| {
                    details
                        .grants
                        .get(target)
                        .and_then(|map| map.get(privilege))
                        .is_some_and(|existing| {
                            existing.via_ownership || existing.locked_by.is_some()
                        })
                })
            })
            .collect();
        if !set.is_empty() {
            result.insert(target.clone(), set);
        }
    }
    result
}

fn original_comparable_grants(details: &RoleDetails) -> BTreeMap<GrantTarget, BTreeSet<Privilege>> {
    let mut result = BTreeMap::new();
    for (target, privileges) in &details.grants {
        let set: BTreeSet<Privilege> = privileges
            .iter()
            .filter(|(_, existing)| !existing.via_ownership && existing.locked_by.is_none())
            .map(|(privilege, _)| *privilege)
            .collect();
        if !set.is_empty() {
            result.insert(target.clone(), set);
        }
    }
    result
}

/// Which dialog mode is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleDialogMode {
    /// Creating a new role.
    Create,
    /// Editing an existing role.
    Modify,
    /// Read-only inspection (read-only connection or system role).
    Inspect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoleAttrFlag {
    CanLogin,
    Superuser,
    CreateDb,
    CreateRole,
    Inherit,
    Replication,
    BypassRls,
}

/// Pure, window-independent form state of the role dialog.
#[derive(Clone)]
pub struct RoleFormData {
    /// Desired role name.
    pub name: String,
    /// Desired comment, as typed in the form.
    pub comment: Option<String>,
    /// Desired role attributes (connection limit and valid-until are read from the text fields).
    pub attributes: RoleAttributes,
    /// Desired grants, keyed by target. May contain empty targets added from the picker.
    pub grants: BTreeMap<GrantTarget, BTreeSet<Privilege>>,
    /// Original role details when modifying/inspecting; `None` when creating.
    pub original: Option<RoleDetails>,
    /// New password, never rendered in SQL previews or logs.
    pub password: String,
    /// Connection limit as typed by the user (`-1` means unlimited).
    pub connection_limit_text: String,
    /// Expiry timestamp as typed by the user.
    pub valid_until_text: String,
}

impl fmt::Debug for RoleFormData {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RoleFormData")
            .field("name", &self.name)
            .field("comment", &self.comment)
            .field("attributes", &self.attributes)
            .field("grants", &self.grants)
            .field("original", &self.original)
            .field(
                "password",
                &if self.password.is_empty() { "" } else { "***" },
            )
            .field("connection_limit_text", &self.connection_limit_text)
            .field("valid_until_text", &self.valid_until_text)
            .finish()
    }
}

impl Default for RoleFormData {
    fn default() -> Self {
        Self::from_new()
    }
}

impl RoleFormData {
    /// Blank form for creating a new role with PostgreSQL defaults.
    pub fn from_new() -> Self {
        let attributes = RoleAttributes::default();
        Self {
            name: String::new(),
            comment: None,
            connection_limit_text: attributes.connection_limit.to_string(),
            valid_until_text: String::new(),
            attributes,
            grants: BTreeMap::new(),
            original: None,
            password: String::new(),
        }
    }

    /// Form hydrated from existing role details.
    pub fn from_details(details: RoleDetails) -> Self {
        let attributes = details.role.attributes.clone();
        let grants = editable_grants(&details);
        let comment = details.role.comment.clone();
        let name = details.role.name.clone();
        let connection_limit_text = attributes.connection_limit.to_string();
        let valid_until_text = attributes.valid_until.clone().unwrap_or_default();
        Self {
            name,
            comment,
            attributes,
            grants,
            original: Some(details),
            password: String::new(),
            connection_limit_text,
            valid_until_text,
        }
    }

    /// Replaces the loaded role details and grants while preserving edited fields.
    ///
    /// Used when switching databases in Modify mode: role attributes are cluster-wide, while
    /// grants are database-scoped.
    pub fn update_grants_from_details(&mut self, details: RoleDetails) {
        self.grants = editable_grants(&details);
        self.original = Some(details);
    }

    fn server_version(&self) -> u32 {
        self.original
            .as_ref()
            .map_or(CREATE_SERVER_VERSION, |details| details.server_version)
    }

    fn attr_flag(&self, flag: RoleAttrFlag) -> bool {
        match flag {
            RoleAttrFlag::CanLogin => self.attributes.can_login,
            RoleAttrFlag::Superuser => self.attributes.superuser,
            RoleAttrFlag::CreateDb => self.attributes.create_db,
            RoleAttrFlag::CreateRole => self.attributes.create_role,
            RoleAttrFlag::Inherit => self.attributes.inherit,
            RoleAttrFlag::Replication => self.attributes.replication,
            RoleAttrFlag::BypassRls => self.attributes.bypass_rls,
        }
    }

    fn set_attr_flag(&mut self, flag: RoleAttrFlag, value: bool) {
        match flag {
            RoleAttrFlag::CanLogin => self.attributes.can_login = value,
            RoleAttrFlag::Superuser => self.attributes.superuser = value,
            RoleAttrFlag::CreateDb => self.attributes.create_db = value,
            RoleAttrFlag::CreateRole => self.attributes.create_role = value,
            RoleAttrFlag::Inherit => self.attributes.inherit = value,
            RoleAttrFlag::Replication => self.attributes.replication = value,
            RoleAttrFlag::BypassRls => self.attributes.bypass_rls = value,
        }
    }

    /// The grantor of a locked privilege, when the original role holds it indirectly.
    pub fn locked_by(&self, target: &GrantTarget, privilege: Privilege) -> Option<&str> {
        self.original
            .as_ref()?
            .grants
            .get(target)?
            .get(&privilege)?
            .locked_by
            .as_deref()
    }

    /// Toggles one privilege on `target`; locked privileges cannot be changed.
    pub fn toggle_privilege(&mut self, target: &GrantTarget, privilege: Privilege) {
        if self.locked_by(target, privilege).is_some() {
            return;
        }
        if !Privilege::allowed_for(target, self.server_version()).contains(&privilege) {
            return;
        }
        let now_empty = {
            let entry = self.grants.entry(target.clone()).or_default();
            if !entry.remove(&privilege) {
                entry.insert(privilege);
            }
            entry.is_empty()
        };
        if now_empty {
            self.grants.remove(target);
        }
    }

    /// Adds an empty grant row for `target` from the picker.
    pub fn add_grant_target(&mut self, target: GrantTarget) {
        self.grants.entry(target).or_default();
    }

    /// Removes a grant row (its revocable privileges are revoked on apply).
    pub fn remove_grant_target(&mut self, target: &GrantTarget) {
        self.grants.remove(target);
    }

    fn normalized_comment(&self) -> Option<String> {
        normalized_comment(self.comment.as_deref())
    }

    /// Builds the frozen role change request, validating every field.
    pub fn to_change(&self) -> Result<RoleChange, Vec<RoleFieldError>> {
        let mut errors = Vec::new();
        let connection_limit = match self.connection_limit_text.trim().parse::<i32>() {
            Ok(limit) => limit,
            Err(_) => {
                errors.push(RoleFieldError {
                    field: "connection_limit",
                    message: "Connection limit must be an integer (-1 for unlimited).".to_string(),
                });
                self.original
                    .as_ref()
                    .map_or(-1, |details| details.role.attributes.connection_limit)
            }
        };
        let attributes = RoleAttributes {
            can_login: self.attributes.can_login,
            superuser: self.attributes.superuser,
            create_db: self.attributes.create_db,
            create_role: self.attributes.create_role,
            inherit: self.attributes.inherit,
            replication: self.attributes.replication,
            bypass_rls: self.attributes.bypass_rls,
            connection_limit,
            valid_until: trimmed_non_empty(&self.valid_until_text),
        };
        let grants = self
            .grants
            .iter()
            .filter(|(_, privileges)| !privileges.is_empty())
            .map(|(target, privileges)| (target.clone(), privileges.clone()))
            .collect();
        let change = RoleChange {
            original: self.original.clone(),
            desired: RoleSpec {
                name: self.name.trim().to_string(),
                comment: self.normalized_comment(),
                attributes,
                grants,
            },
            password: (!self.password.is_empty()).then(|| SecretText::new(self.password.clone())),
        };
        match validate_role_change(&change) {
            Ok(()) if errors.is_empty() => Ok(change),
            Ok(()) => Err(errors),
            Err(validation_errors) => {
                errors.extend(validation_errors);
                Err(errors)
            }
        }
    }

    /// Validation errors for the current form values.
    pub fn field_errors(&self) -> Vec<RoleFieldError> {
        match self.to_change() {
            Ok(_) => Vec::new(),
            Err(errors) => errors,
        }
    }

    /// Live SQL preview; the password is always redacted.
    pub fn preview_sql(&self, mode: RoleDialogMode) -> String {
        match mode {
            RoleDialogMode::Inspect => self
                .original
                .as_ref()
                .and_then(|details| role_script(details).ok())
                .unwrap_or_else(|| "-- No definition available".to_string()),
            RoleDialogMode::Create | RoleDialogMode::Modify => match self.to_change() {
                Ok(change) => redacted_change_sql(&change),
                Err(_) => "-- No changes".to_string(),
            },
        }
    }

    /// Whether any editable grant privilege differs from the original role.
    pub fn has_pending_grant_edits(&self) -> bool {
        let current = comparable_grants(&self.grants, self.original.as_ref());
        match &self.original {
            Some(details) => current != original_comparable_grants(details),
            None => !current.is_empty(),
        }
    }

    fn has_any_field_edit(&self) -> bool {
        !self.name.is_empty()
            || self
                .comment
                .as_deref()
                .is_some_and(|comment| !comment.is_empty())
            || self.attributes != RoleAttributes::default()
            || self.connection_limit_text.trim() != "-1"
            || !self.valid_until_text.trim().is_empty()
            || !self.grants.is_empty()
            || !self.password.is_empty()
    }

    /// Whether the form differs from the original role (or is a valid new role).
    pub fn is_dirty(&self) -> bool {
        let Some(original) = &self.original else {
            return self.to_change().is_ok() || self.has_any_field_edit();
        };
        if self.name.trim() != original.role.name {
            return true;
        }
        if self.normalized_comment() != normalized_comment(original.role.comment.as_deref()) {
            return true;
        }
        let original_attributes = &original.role.attributes;
        if self.attributes.can_login != original_attributes.can_login
            || self.attributes.superuser != original_attributes.superuser
            || self.attributes.create_db != original_attributes.create_db
            || self.attributes.create_role != original_attributes.create_role
            || self.attributes.inherit != original_attributes.inherit
            || self.attributes.replication != original_attributes.replication
            || self.attributes.bypass_rls != original_attributes.bypass_rls
        {
            return true;
        }
        let limit_matches = self
            .connection_limit_text
            .trim()
            .parse::<i32>()
            .is_ok_and(|limit| limit == original_attributes.connection_limit);
        if !limit_matches {
            return true;
        }
        let desired_valid = trimmed_non_empty(&self.valid_until_text);
        let original_valid = original_attributes
            .valid_until
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let same_valid = match (desired_valid.as_deref(), original_valid) {
            (None, None) => true,
            (Some(desired), Some(current)) => {
                match (
                    normalize_valid_until(desired),
                    normalize_valid_until(current),
                ) {
                    (Some(left), Some(right)) => left == right,
                    _ => desired == current,
                }
            }
            _ => false,
        };
        if !same_valid {
            return true;
        }
        if comparable_grants(&self.grants, Some(original)) != original_comparable_grants(original) {
            return true;
        }
        !self.password.is_empty()
    }

    /// Safety warnings shown for destructive or risky role edits.
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let Some(original) = &self.original else {
            return warnings;
        };
        if original.is_current_user {
            if original.role.attributes.can_login && !self.attributes.can_login {
                warnings.push(
                    "Removing LOGIN from the current user may lock this session out.".to_string(),
                );
            }
            if original.role.attributes.superuser && !self.attributes.superuser {
                warnings.push(
                    "Removing SUPERUSER from the current user may remove administrative access."
                        .to_string(),
                );
            }
        }
        if !self.name.trim().is_empty()
            && self.name.trim() != original.role.name
            && self.password.is_empty()
        {
            warnings.push(
                "Renaming a role without a new password clears MD5 passwords in PostgreSQL."
                    .to_string(),
            );
        }
        warnings
    }
}

struct RoleInputs {
    name: Entity<InputState>,
    comment: Entity<InputState>,
    password: Entity<InputState>,
    connection_limit: Entity<InputState>,
    valid_until: Entity<InputState>,
    grant_filter: Entity<InputState>,
}

impl RoleInputs {
    fn new(
        form: &RoleFormData,
        mode: RoleDialogMode,
        window: &mut Window,
        cx: &mut Context<RoleDialogView>,
    ) -> Self {
        let password_placeholder = if mode == RoleDialogMode::Create {
            "Optional password"
        } else {
            "•••• (unchanged)"
        };
        Self {
            name: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Role name")
                    .default_value(form.name.clone())
            }),
            comment: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("Optional comment")
                    .default_value(form.comment.clone().unwrap_or_default())
            }),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(password_placeholder)
                    .masked(true)
            }),
            connection_limit: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("-1")
                    .default_value(form.connection_limit_text.clone())
            }),
            valid_until: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("YYYY-MM-DD HH:MM:SS")
                    .default_value(form.valid_until_text.clone())
            }),
            grant_filter: cx.new(|cx| InputState::new(window, cx).placeholder("Filter objects…")),
        }
    }
}

/// Snapshot of the connection identity checked while a production confirmation is open.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileSnapshot {
    kind: kestrel_core::ServiceKind,
    host: String,
    port: Option<u16>,
    auth: kestrel_core::AuthMethod,
    database: Option<String>,
    tls: kestrel_core::TlsMode,
    name: String,
    environment: kestrel_core::Environment,
    read_only: bool,
}

impl ProfileSnapshot {
    fn from_profile(profile: &ConnectionProfile) -> Self {
        Self {
            kind: profile.kind,
            host: profile.host.clone(),
            port: profile.port,
            auth: profile.auth.clone(),
            database: profile.database.clone(),
            tls: profile.tls,
            name: profile.name.clone(),
            environment: profile.environment,
            read_only: profile.read_only,
        }
    }
}

/// Dialog view for creating, modifying or inspecting a PostgreSQL role.
pub struct RoleDialogView {
    connection_id: Uuid,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    form: RoleFormData,
    mode: RoleDialogMode,
    role_name: Option<String>,
    inputs: RoleInputs,
    selected_database: Option<String>,
    databases: Vec<String>,
    hydrated: bool,
    loading_details: bool,
    details_in_flight: bool,
    load_generation: u64,
    load_error: Option<String>,
    picker_error: Option<String>,
    applying: bool,
    apply_error: Option<String>,
    preview_open: bool,
    picker_open: bool,
    dialog_id: Option<DialogId>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl RoleDialogView {
    /// Builds the dialog view and starts loading details when inspecting/modifying a role.
    pub fn new(
        connection_id: Uuid,
        role: Option<String>,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let profile = profiles.read(cx).profile(connection_id).cloned();
        let read_only = profile.as_ref().is_some_and(|profile| profile.read_only);
        let role_name = role;
        let inferred_system = role_name
            .as_deref()
            .is_some_and(|name| name.to_ascii_lowercase().starts_with("pg_"));
        let mode = match &role_name {
            None => RoleDialogMode::Create,
            Some(_) if read_only || inferred_system => RoleDialogMode::Inspect,
            Some(_) => RoleDialogMode::Modify,
        };
        let form = RoleFormData::from_new();
        let inputs = RoleInputs::new(&form, mode, window, cx);
        let selected_database = profile.as_ref().and_then(|profile| {
            let databases = connections
                .read(cx)
                .catalog(connection_id)
                .and_then(|catalog| catalog.databases().data())
                .map(Vec::as_slice);
            crate::connections::resolved_primary_database(profile, databases)
        });
        let hydrated = role_name.is_none();
        let focus_handle = cx.focus_handle();
        let mut this = Self {
            connection_id,
            profiles,
            connections: connections.clone(),
            form,
            mode,
            role_name,
            inputs,
            selected_database,
            databases: Vec::new(),
            hydrated,
            loading_details: false,
            details_in_flight: false,
            load_generation: 0,
            load_error: None,
            picker_error: None,
            applying: false,
            apply_error: None,
            preview_open: true,
            picker_open: false,
            dialog_id: None,
            focus_handle,
            _subscriptions: Vec::new(),
        };

        this._subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, window, cx| {
                this.on_connection_event(event, window, cx);
            },
        ));
        let inputs = [
            this.inputs.name.clone(),
            this.inputs.comment.clone(),
            this.inputs.password.clone(),
            this.inputs.connection_limit.clone(),
            this.inputs.valid_until.clone(),
            this.inputs.grant_filter.clone(),
        ];
        for input in inputs {
            this._subscriptions
                .push(cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.sync_form(cx);
                        cx.notify();
                    }
                }));
        }

        this.refresh_databases(cx);
        let connection_id = this.connection_id;
        let selected_database = this.selected_database.clone();
        this.connections.update(cx, |manager, cx| {
            if let Some(database) = selected_database {
                manager.ensure_database_connected(connection_id, database, cx);
            } else {
                manager.ensure_connected(connection_id, cx);
            }
            manager.load_databases(connection_id, cx);
        });
        if this.role_name.is_some() {
            this.load_role_details(window, cx);
        }
        this
    }

    /// Current dialog mode.
    pub fn mode(&self) -> RoleDialogMode {
        self.mode
    }

    /// Current pure form state.
    pub fn form(&self) -> &RoleFormData {
        &self.form
    }

    /// Whether the primary Apply button is enabled.
    pub fn apply_enabled(&self) -> bool {
        if self.mode == RoleDialogMode::Inspect
            || self.applying
            || self.loading_details
            || self.load_error.is_some()
        {
            return false;
        }
        self.form.is_dirty() && self.form.to_change().is_ok()
    }

    /// Whether editable controls are disabled.
    pub fn inputs_disabled(&self) -> bool {
        self.mode == RoleDialogMode::Inspect
            || self.applying
            || (self.loading_details && !self.hydrated)
    }

    fn apply_label(&self) -> &'static str {
        match self.mode {
            RoleDialogMode::Create => "Create Role",
            RoleDialogMode::Modify | RoleDialogMode::Inspect => "Apply Changes",
        }
    }

    fn dialog_title(&self) -> String {
        let display_name = {
            let typed = self.form.name.trim();
            if !typed.is_empty() {
                typed.to_string()
            } else {
                self.role_name.clone().unwrap_or_default()
            }
        };
        match self.mode {
            RoleDialogMode::Create => "New Role".to_string(),
            RoleDialogMode::Modify => format!("Modify Role — {display_name}"),
            RoleDialogMode::Inspect => format!("Inspect Role — {display_name}"),
        }
    }

    fn sync_form(&mut self, cx: &App) {
        self.form.name = self.inputs.name.read(cx).value().to_string();
        let comment = self.inputs.comment.read(cx).value().to_string();
        self.form.comment = if comment.is_empty() {
            None
        } else {
            Some(comment)
        };
        self.form.password = self.inputs.password.read(cx).value().to_string();
        self.form.connection_limit_text = self.inputs.connection_limit.read(cx).value().to_string();
        self.form.valid_until_text = self.inputs.valid_until.read(cx).value().to_string();
    }

    fn sync_inputs_from_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.form.name.clone();
        let comment = self.form.comment.clone().unwrap_or_default();
        let password = self.form.password.clone();
        let connection_limit = self.form.connection_limit_text.clone();
        let valid_until = self.form.valid_until_text.clone();
        self.inputs
            .name
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.inputs
            .comment
            .update(cx, |input, cx| input.set_value(comment, window, cx));
        self.inputs
            .password
            .update(cx, |input, cx| input.set_value(password, window, cx));
        self.inputs.connection_limit.update(cx, |input, cx| {
            input.set_value(connection_limit, window, cx)
        });
        self.inputs
            .valid_until
            .update(cx, |input, cx| input.set_value(valid_until, window, cx));
    }

    fn refresh_databases(&mut self, cx: &App) {
        let profile = self.profiles.read(cx).profile(self.connection_id).cloned();
        let mut databases = self
            .connections
            .read(cx)
            .catalog(self.connection_id)
            .and_then(|catalog| catalog.databases().data())
            .cloned()
            .unwrap_or_default();
        if let Some(configured) = profile
            .as_ref()
            .and_then(|profile| profile.database.clone())
            .filter(|database| !database.is_empty())
            && !databases.contains(&configured)
        {
            databases.push(configured);
        }
        if let Some(selected) = &self.selected_database
            && !databases.contains(selected)
        {
            databases.insert(0, selected.clone());
        }
        if self.selected_database.is_none() {
            self.selected_database = profile
                .as_ref()
                .and_then(|profile| {
                    crate::connections::resolved_primary_database(profile, Some(&databases))
                })
                .or_else(|| databases.first().cloned());
        }
        self.databases = databases;
    }

    fn on_connection_event(
        &mut self,
        event: &ConnectionEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let relevant = match event {
            ConnectionEvent::StateChanged(id) => *id == self.connection_id,
            ConnectionEvent::CatalogChanged(id, scope) => {
                *id == self.connection_id
                    && matches!(
                        scope,
                        CatalogScope::All
                            | CatalogScope::Databases
                            | CatalogScope::Tables { .. }
                            | CatalogScope::Sequences { .. }
                            | CatalogScope::AdminObjects { .. }
                    )
            }
        };
        if !relevant {
            return;
        }
        self.refresh_databases(cx);
        let connection_id = self.connection_id;
        self.connections
            .update(cx, |manager, cx| manager.load_databases(connection_id, cx));
        if self.picker_open {
            self.reload_picker_catalog_if_ready(cx);
        }
        if self.role_name.is_some() && self.loading_details && !self.details_in_flight {
            let provider_ready = self
                .connections
                .read(cx)
                .sql_admin_for_database(self.connection_id, self.selected_database.as_deref())
                .is_some();
            if provider_ready {
                self.load_role_details(window, cx);
            } else if let Some(database) = self.selected_database.clone()
                && let ConnectionStatus::Failed(message) = self
                    .connections
                    .read(cx)
                    .database_status(self.connection_id, &database)
            {
                self.loading_details = false;
                self.load_error = Some(message);
            }
        }
        cx.notify();
    }

    fn load_role_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(role_name) = self.role_name.clone() else {
            return;
        };
        let database = self.selected_database.clone();
        let generation = self.load_generation.wrapping_add(1);
        self.load_generation = generation;
        self.loading_details = true;
        self.load_error = None;
        let provider = self
            .connections
            .read(cx)
            .sql_admin_for_database(self.connection_id, database.as_deref());
        let Some(provider) = provider else {
            self.details_in_flight = false;
            let connection_id = self.connection_id;
            self.connections.update(cx, |manager, cx| {
                if let Some(database) = database {
                    manager.ensure_database_connected(connection_id, database, cx);
                } else {
                    manager.ensure_connected(connection_id, cx);
                }
            });
            cx.notify();
            return;
        };
        self.details_in_flight = true;
        cx.notify();
        let task = runtime::spawn_io(cx, async move { provider.role_details(&role_name).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.load_generation != generation {
                    return;
                }
                this.details_in_flight = false;
                this.loading_details = false;
                match result {
                    Ok(details) => {
                        this.load_error = None;
                        let read_only = this
                            .profiles
                            .read(cx)
                            .profile(this.connection_id)
                            .is_some_and(|profile| profile.read_only);
                        let inspect = this.mode == RoleDialogMode::Inspect
                            || read_only
                            || details.role.is_system;
                        if inspect {
                            this.mode = RoleDialogMode::Inspect;
                            this.form = RoleFormData::from_details(details);
                            this.sync_inputs_from_form(window, cx);
                        } else if !this.hydrated {
                            this.form = RoleFormData::from_details(details);
                            this.sync_inputs_from_form(window, cx);
                        } else {
                            this.form.update_grants_from_details(details);
                        }
                        this.hydrated = true;
                    }
                    Err(err) => {
                        this.load_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_database(&mut self, database: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_database.as_deref() == Some(database.as_str()) {
            return;
        }
        if self.form.has_pending_grant_edits() || self.applying {
            return;
        }
        self.selected_database = Some(database);
        self.apply_error = None;
        if self.mode == RoleDialogMode::Create {
            self.form.grants.clear();
        }
        let connection_id = self.connection_id;
        let selected_database = self.selected_database.clone();
        self.connections.update(cx, |manager, cx| {
            if let Some(database) = selected_database {
                manager.ensure_database_connected(connection_id, database, cx);
            } else {
                manager.ensure_connected(connection_id, cx);
            }
        });
        if self.picker_open {
            self.load_picker_catalog(cx);
        }
        if self.role_name.is_some() {
            self.load_role_details(window, cx);
        }
        cx.notify();
    }

    fn load_picker_catalog(&mut self, cx: &mut Context<Self>) {
        let Some(database) = self.selected_database.clone() else {
            return;
        };
        let connection_id = self.connection_id;
        self.picker_error = None;
        self.connections.update(cx, |manager, cx| {
            manager.ensure_database_connected(connection_id, database.clone(), cx);
            manager.load_tables(connection_id, Some(database.clone()), None, cx);
            manager.load_sequences(connection_id, Some(database), cx);
        });
    }

    /// Reloads the picker catalog after a connection event only when its database session is
    /// already ready, so a failed connection never triggers another reconnect attempt.
    fn reload_picker_catalog_if_ready(&mut self, cx: &mut Context<Self>) {
        let Some(database) = self.selected_database.clone() else {
            return;
        };
        let status = self
            .connections
            .read(cx)
            .database_status(self.connection_id, &database);
        match status {
            ConnectionStatus::Ready => {
                self.picker_error = None;
                let connection_id = self.connection_id;
                self.connections.update(cx, |manager, cx| {
                    manager.load_tables(connection_id, Some(database.clone()), None, cx);
                    manager.load_sequences(connection_id, Some(database), cx);
                });
            }
            ConnectionStatus::Failed(message) => {
                self.picker_error = Some(message);
            }
            ConnectionStatus::Idle | ConnectionStatus::Connecting => {}
        }
    }

    fn picker_candidates(&self, cx: &App) -> Vec<GrantTarget> {
        let Some(database) = self.selected_database.clone() else {
            return Vec::new();
        };
        let mut targets = BTreeSet::new();
        targets.insert(GrantTarget::Database(database.clone()));
        if let Some(catalog) = self.connections.read(cx).catalog(self.connection_id) {
            for table in catalog.tables_in_database(&database) {
                let schema = table.schema.clone().unwrap_or_else(|| "public".to_string());
                targets.insert(GrantTarget::Schema(schema.clone()));
                targets.insert(GrantTarget::Table {
                    schema,
                    name: table.name.clone(),
                });
            }
            if let Some(sequences) = catalog.sequences(Some(&database)).and_then(Loadable::data) {
                for sequence in sequences {
                    let schema = sequence
                        .schema
                        .clone()
                        .unwrap_or_else(|| "public".to_string());
                    targets.insert(GrantTarget::Schema(schema.clone()));
                    targets.insert(GrantTarget::Sequence {
                        schema,
                        name: sequence.name.clone(),
                    });
                }
            }
        }
        let query = self
            .inputs
            .grant_filter
            .read(cx)
            .value()
            .trim()
            .to_lowercase();
        targets
            .into_iter()
            .filter(|target| !self.form.grants.contains_key(target))
            .filter(|target| {
                query.is_empty()
                    || target_label(target).to_lowercase().contains(&query)
                    || target_kind_label(target).to_lowercase().contains(&query)
            })
            .collect()
    }

    /// Copies the redacted SQL preview to the clipboard.
    pub fn copy_sql(&mut self, cx: &mut Context<Self>) {
        let sql = self.form.preview_sql(self.mode);
        cx.write_to_clipboard(ClipboardItem::new_string(sql));
        cx.notify();
    }

    /// Validates and applies the form, opening the production confirmation when required.
    pub fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying || self.mode == RoleDialogMode::Inspect {
            return;
        }
        self.sync_form(cx);
        self.apply_error = None;
        let change = match self.form.to_change() {
            Ok(change) => change,
            Err(_) => {
                cx.notify();
                return;
            }
        };
        let Some(profile) = self.profiles.read(cx).profile(self.connection_id).cloned() else {
            self.apply_error = Some("Connection profile no longer exists.".to_string());
            cx.notify();
            return;
        };
        if profile.read_only {
            self.apply_error =
                Some("Connection is read-only — role changes cannot be applied.".to_string());
            cx.notify();
            return;
        }
        let snapshot = ProfileSnapshot::from_profile(&profile);
        let selected_database = self.selected_database.clone();
        if env_style::requires_write_confirmation(profile.environment, profile.read_only) {
            let sql = redacted_change_sql(&change);
            let database = selected_database
                .clone()
                .or_else(|| profile.database.clone())
                .unwrap_or_else(|| "default".to_string());
            let view = cx.entity().downgrade();
            let change_for_confirm = change;
            let database_for_confirm = selected_database.clone();
            open_prod_query_confirm_dialog(
                sql,
                Dialect::Postgres,
                profile.name.clone(),
                database,
                move |window, cx| {
                    let snapshot = snapshot.clone();
                    let change = change_for_confirm.clone();
                    let database = database_for_confirm.clone();
                    let _ = view.update(cx, |this, cx| {
                        this.confirm_apply(snapshot, change, database, window, cx);
                    });
                },
                window,
                cx,
            );
            cx.notify();
            return;
        }
        self.start_apply(change, selected_database, window, cx);
    }

    fn confirm_apply(
        &mut self,
        snapshot: ProfileSnapshot,
        change: RoleChange,
        selected_database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.applying || self.mode == RoleDialogMode::Inspect {
            return;
        }
        let Some(profile) = self.profiles.read(cx).profile(self.connection_id).cloned() else {
            self.apply_error =
                Some("Connection profile no longer exists — role change cancelled.".to_string());
            cx.notify();
            return;
        };
        if profile.read_only {
            self.apply_error = Some("Connection is read-only — role change cancelled.".to_string());
            cx.notify();
            return;
        }
        if ProfileSnapshot::from_profile(&profile) != snapshot {
            self.apply_error =
                Some("Connection changed while confirming — role change cancelled.".to_string());
            cx.notify();
            return;
        }
        self.start_apply(change, selected_database, window, cx);
    }

    fn start_apply(
        &mut self,
        change: RoleChange,
        selected_database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.applying {
            return;
        }
        let window_handle = window.window_handle();
        let provider = self
            .connections
            .read(cx)
            .sql_admin_for_database(self.connection_id, selected_database.as_deref());
        let Some(provider) = provider else {
            self.apply_error = Some(match selected_database {
                Some(database) => {
                    format!("Not connected to database {database} — role change not applied.")
                }
                None => "Not connected — role change not applied.".to_string(),
            });
            cx.notify();
            return;
        };
        self.applying = true;
        self.apply_error = None;
        cx.notify();

        let connection_id = self.connection_id;
        let connections = self.connections.clone();
        let dialog_id = self.dialog_id;
        let password_input = self.inputs.password.clone();
        let task = runtime::spawn_io(cx, async move { provider.apply_role_change(change).await });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let refresh = result.is_ok() || matches!(result, Err(CoreError::CommitUnknown(_)));
            if refresh {
                connections.update(cx, |manager, cx| {
                    manager.refresh(
                        connection_id,
                        CatalogScope::AdminObjects {
                            database: None,
                            kind: AdminObjectKind::Roles,
                        },
                        cx,
                    );
                });
            }
            match result {
                Ok(()) => {
                    let _ = window_handle.update(cx, |_, window, cx| {
                        password_input.update(cx, |input, cx| input.set_value("", window, cx));
                        if let Some(id) = dialog_id {
                            window.close_dialog_by_id(id, cx);
                        }
                    });
                    let _ = this.update(cx, |this, cx| {
                        this.applying = false;
                        this.form.password.clear();
                        this.apply_error = None;
                        cx.notify();
                    });
                }
                Err(err) => {
                    let message = err.to_string();
                    let _ = this.update(cx, |this, cx| {
                        this.applying = false;
                        this.apply_error = Some(message);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn render_header(&self, theme: &Theme, cx: &App) -> AnyElement {
        let inspect = self.mode == RoleDialogMode::Inspect;
        let profile = self.profiles.read(cx).profile(self.connection_id).cloned();
        let mut header = h_flex()
            .id("role-dialog-header")
            .debug_selector(|| "role-dialog-header".to_string())
            .w_full()
            .min_w_0()
            .items_center()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary.opacity(0.3));
        if let Some(profile) = &profile {
            header = header.child(env_style::tag(profile.environment)).child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(profile.name.clone()),
            );
            if let Some(database) = &self.selected_database {
                header = header
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("/"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(database.clone()),
                    );
            }
        } else {
            header = header.child(
                div()
                    .text_sm()
                    .text_color(theme.danger)
                    .child("Connection profile unavailable"),
            );
        }
        if inspect {
            header = header.child(div().flex_1()).child(
                div()
                    .debug_selector(|| "role-read-only-pill".to_string())
                    .child(Tag::warning().small().outline().child("READ-ONLY")),
            );
        }
        header.into_any_element()
    }

    fn render_attributes(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let inspect = self.mode == RoleDialogMode::Inspect;
        let disabled = self.inputs_disabled();
        let field_errors = if inspect {
            Vec::new()
        } else {
            self.form.field_errors()
        };
        let error_for = |field: &str| {
            field_errors
                .iter()
                .find(|error| error.field == field)
                .map(|error| error.message.clone())
        };
        let name_error = error_for("name");
        let comment_error = error_for("comment");
        let password_error = error_for("password");
        let limit_error = error_for("connection_limit");
        let valid_error = error_for("valid_until");

        let name_input = Input::new(&self.inputs.name)
            .id("role-name-input")
            .w_full()
            .disabled(disabled);
        let password_input = Input::new(&self.inputs.password)
            .id("role-password-input")
            .w_full()
            .mask_toggle()
            .disabled(disabled);
        let comment_input = Input::new(&self.inputs.comment)
            .id("role-comment-input")
            .w_full()
            .disabled(disabled);
        let limit_input = Input::new(&self.inputs.connection_limit)
            .id("role-connection-limit-input")
            .w_full()
            .disabled(disabled);
        let valid_input = Input::new(&self.inputs.valid_until)
            .id("role-valid-until-input")
            .w_full()
            .disabled(disabled);

        let name_and_password = if inspect {
            h_flex().w_full().min_w_0().child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(labeled("Name", name_input, name_error, cx)),
            )
        } else {
            h_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .items_start()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(labeled("Name", name_input, name_error, cx)),
                )
                .child(div().w(px(260.)).flex_shrink_0().child(labeled(
                    "Password",
                    password_input,
                    password_error,
                    cx,
                )))
        };

        let flags = [
            (RoleAttrFlag::CanLogin, "role-attr-can-login", "Can Log In"),
            (RoleAttrFlag::Superuser, "role-attr-superuser", "Superuser"),
            (RoleAttrFlag::CreateDb, "role-attr-create-db", "Create DB"),
            (
                RoleAttrFlag::CreateRole,
                "role-attr-create-role",
                "Create Role",
            ),
            (RoleAttrFlag::Inherit, "role-attr-inherit", "Inherit"),
            (
                RoleAttrFlag::Replication,
                "role-attr-replication",
                "Replication",
            ),
            (
                RoleAttrFlag::BypassRls,
                "role-attr-bypass-rls",
                "Bypass RLS",
            ),
        ];
        let mut checkbox_rows = v_flex().gap_2().w_full().min_w_0();
        for chunk in flags.chunks(2) {
            let mut row = h_flex().w_full().min_w_0().gap_4().items_center();
            for (flag, id, label) in chunk {
                let flag = *flag;
                row = row.child(
                    div().flex_1().min_w_0().child(
                        Checkbox::new(*id)
                            .checked(self.form.attr_flag(flag))
                            .disabled(disabled)
                            .label(*label)
                            .on_change(cx.listener(move |this, checked, _, cx| {
                                this.form.set_attr_flag(flag, *checked);
                                cx.notify();
                            })),
                    ),
                );
            }
            if chunk.len() == 1 {
                row = row.child(div().flex_1());
            }
            checkbox_rows = checkbox_rows.child(row);
        }

        let member_of = self
            .form
            .original
            .as_ref()
            .map(|details| details.member_of.clone())
            .unwrap_or_default();

        let mut card = v_flex()
            .id("role-attributes-section")
            .debug_selector(|| "role-attributes-section".to_string())
            .w_full()
            .min_w_0()
            .gap_3()
            .p_3()
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.25))
            .border_1()
            .border_color(theme.border)
            .child(section_label("Role Attributes", cx))
            .child(name_and_password)
            .child(labeled("Comment", comment_input, comment_error, cx))
            .child(checkbox_rows)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .items_start()
                    .child(div().w(px(170.)).flex_shrink_0().child(labeled(
                        "Connection Limit",
                        limit_input,
                        limit_error,
                        cx,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled(
                        "Valid Until (UTC)",
                        valid_input,
                        valid_error,
                        cx,
                    ))),
            );
        if !member_of.is_empty() {
            card = card.child(
                v_flex()
                    .gap_1()
                    .debug_selector(|| "role-member-of".to_string())
                    .child(section_label("Member of", cx))
                    .child(
                        h_flex().flex_wrap().gap_1().children(
                            member_of
                                .into_iter()
                                .map(|role| Tag::secondary().small().child(role)),
                        ),
                    ),
            );
        }
        card.into_any_element()
    }

    fn render_grants(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let inspect = self.mode == RoleDialogMode::Inspect;
        let disabled = self.inputs_disabled() || self.loading_details;
        let pending_grants = self.form.has_pending_grant_edits();
        let server_version = self.form.server_version();
        let databases = self.databases.clone();
        let selected_database = self.selected_database.clone();
        let picker_open = self.picker_open;
        let picker_error = self.picker_error.clone();
        let picker_candidates = if picker_open && !inspect {
            self.picker_candidates(cx)
        } else {
            Vec::new()
        };

        let mut database_row = h_flex()
            .id("role-db-selector")
            .debug_selector(|| "role-db-selector".to_string())
            .w_full()
            .flex_wrap()
            .gap_1()
            .items_center();
        if databases.is_empty() {
            database_row = database_row.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No databases available."),
            );
        }
        for database in &databases {
            let selected = selected_database.as_deref() == Some(database.as_str());
            let database_for_click = database.clone();
            database_row = database_row.child(
                Button::new(format!("role-db-{database}"))
                    .small()
                    .when(selected, |button| button.primary())
                    .when(!selected, |button| button.outline())
                    .label(database.clone())
                    .disabled(pending_grants || self.applying)
                    .tooltip(if pending_grants {
                        "Apply or discard pending grant edits before switching databases"
                    } else {
                        "Show grants for this database"
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_database(database_for_click.clone(), window, cx);
                    })),
            );
        }

        let grants: Vec<(GrantTarget, BTreeSet<Privilege>)> = self
            .form
            .grants
            .iter()
            .map(|(target, privileges)| (target.clone(), privileges.clone()))
            .collect();
        let mut grants_list = v_flex()
            .id("role-grants-list")
            .debug_selector(|| "role-grants-list".to_string())
            .w_full()
            .min_w_0()
            .max_h(px(260.))
            .overflow_y_scroll()
            .gap_2();
        if grants.is_empty() {
            grants_list = grants_list.child(
                div()
                    .py_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if inspect {
                        "No grants in this database."
                    } else {
                        "No grants. Use + Add grant to add one."
                    }),
            );
        }
        for (target, privileges) in grants {
            let mut chips = h_flex().flex_wrap().gap_1().w_full().min_w_0();
            for privilege in Privilege::allowed_for(&target, server_version) {
                let locked_by = self.form.locked_by(&target, *privilege).map(str::to_string);
                let active = locked_by.is_some() || privileges.contains(privilege);
                let chip_id = format!(
                    "role-chip-{}-{}",
                    target_slug(&target),
                    privilege.as_sql().to_ascii_lowercase()
                );
                let chip = if let Some(grantor) = locked_by {
                    Button::new(chip_id.clone())
                        .small()
                        .outline()
                        .disabled(true)
                        .tooltip(format!("Granted by {grantor} — cannot be revoked here"))
                        .debug_selector(move || chip_id.clone())
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(Icon::from(Lucide::Lock).xsmall())
                                .child(privilege.as_sql()),
                        )
                } else {
                    let target_for_click = target.clone();
                    let privilege_for_click = *privilege;
                    let mut button = Button::new(chip_id.clone())
                        .small()
                        .disabled(disabled)
                        .debug_selector(move || chip_id.clone())
                        .label(privilege.as_sql())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.form
                                .toggle_privilege(&target_for_click, privilege_for_click);
                            cx.notify();
                        }));
                    button = if active {
                        button.primary()
                    } else {
                        button.outline()
                    };
                    button
                };
                chips = chips.child(chip);
            }
            let remove_button = if inspect {
                None
            } else {
                let target_for_remove = target.clone();
                Some(
                    Button::new(format!("role-remove-grant-{}", target_slug(&target)))
                        .small()
                        .ghost()
                        .label("−")
                        .tooltip("Remove grant")
                        .disabled(disabled)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.form.remove_grant_target(&target_for_remove);
                            cx.notify();
                        })),
                )
            };
            let mut row = v_flex()
                .w_full()
                .min_w_0()
                .gap_2()
                .p_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.15))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .items_center()
                        .gap_2()
                        .child(
                            Icon::from(target_icon(&target))
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.foreground)
                                .child(target_label(&target)),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(target_kind_label(&target)),
                        )
                        .child(div().flex_1())
                        .when_some(remove_button, |this, button| this.child(button)),
                )
                .child(chips);
            if privileges.is_empty() {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Select privileges to grant on this object."),
                );
            }
            grants_list = grants_list.child(row);
        }

        let mut card = v_flex()
            .id("role-grants-section")
            .debug_selector(|| "role-grants-section".to_string())
            .w_full()
            .min_w_0()
            .gap_3()
            .p_3()
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.25))
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(section_label("Grants", cx))
                    .child(div().flex_1())
                    .when(pending_grants, |this| {
                        this.child(
                            Tag::warning()
                                .small()
                                .outline()
                                .child("Pending grant edits"),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .child(section_label("Database", cx))
                    .child(database_row),
            )
            .child(grants_list);

        if !inspect {
            card = card.child(
                Button::new("role-add-grant")
                    .small()
                    .outline()
                    .label("+ Add grant")
                    .disabled(disabled)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.picker_open = !this.picker_open;
                        if this.picker_open {
                            this.load_picker_catalog(cx);
                        }
                        cx.notify();
                    })),
            );
        }

        if picker_open && !inspect {
            let mut list = v_flex()
                .id("role-grant-picker-list")
                .debug_selector(|| "role-grant-picker-list".to_string())
                .w_full()
                .min_w_0()
                .max_h(px(180.))
                .overflow_y_scroll()
                .gap_1();
            if picker_candidates.is_empty() {
                list = list.child(
                    div()
                        .py_2()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("No matching objects."),
                );
            }
            for target in picker_candidates {
                let label = format!("{} · {}", target_kind_label(&target), target_label(&target));
                let pick_id = format!("role-pick-{}", target_slug(&target));
                let target_for_pick = target.clone();
                list = list.child(
                    Button::new(pick_id.clone())
                        .small()
                        .ghost()
                        .w_full()
                        .disabled(disabled)
                        .debug_selector(move || pick_id.clone())
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.form.add_grant_target(target_for_pick.clone());
                            this.picker_open = false;
                            cx.notify();
                        })),
                );
            }
            let mut picker = v_flex()
                .id("role-grant-picker")
                .debug_selector(|| "role-grant-picker".to_string())
                .w_full()
                .min_w_0()
                .gap_2()
                .p_2()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.2))
                .child(
                    Input::new(&self.inputs.grant_filter)
                        .id("role-grant-filter-input")
                        .small()
                        .w_full()
                        .cleanable(true),
                );
            if let Some(error) = picker_error {
                picker = picker.child(
                    div()
                        .id("role-picker-error")
                        .debug_selector(|| "role-picker-error".to_string())
                        .w_full()
                        .min_w_0()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(error),
                );
            }
            card = card.child(picker.child(list));
        }

        card = card.child(div().text_xs().text_color(theme.muted_foreground).child(
            "Ownership, column-level and default privileges are not listed. PUBLIC and \
                     inherited privileges are locked.",
        ));
        card.into_any_element()
    }

    fn render_preview(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let sql = self.form.preview_sql(self.mode);
        let preview_open = self.preview_open;
        let sql_for_copy = sql.clone();
        let mut card = v_flex()
            .id("role-preview-section")
            .debug_selector(|| "role-preview-section".to_string())
            .w_full()
            .min_w_0()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.25))
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("role-preview-toggle")
                            .small()
                            .ghost()
                            .debug_selector(|| "role-preview-toggle".to_string())
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Icon::from(if preview_open {
                                            Lucide::ChevronDown
                                        } else {
                                            Lucide::ChevronRight
                                        })
                                        .small(),
                                    )
                                    .child("Live SQL Preview"),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.preview_open = !this.preview_open;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("role-copy-sql")
                            .small()
                            .outline()
                            .debug_selector(|| "role-copy-sql".to_string())
                            .label("Copy SQL")
                            .tooltip("Copy redacted SQL to clipboard")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    sql_for_copy.clone(),
                                ));
                            })),
                    ),
            );
        if preview_open {
            card = card.child(
                div()
                    .id("role-sql-preview")
                    .debug_selector(|| "role-sql-preview".to_string())
                    .w_full()
                    .min_w_0()
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .overflow_x_scroll()
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .child(highlight_text(&sql, "sql", theme)),
            );
        }
        card.into_any_element()
    }

    fn render_banners(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut container = v_flex().w_full().min_w_0().gap_2();

        if self.loading_details {
            container = container.child(
                h_flex()
                    .id("role-loading")
                    .debug_selector(|| "role-loading".to_string())
                    .w_full()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .child(Spinner::new().xsmall())
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Loading role details…"),
                    ),
            );
        }
        if let Some(error) = &self.load_error {
            container = container.child(
                v_flex()
                    .id("role-load-error")
                    .debug_selector(|| "role-load-error".to_string())
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .p_3()
                    .rounded(theme.radius)
                    .bg(theme.danger.opacity(0.1))
                    .border_1()
                    .border_color(theme.danger)
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.danger)
                            .child(error.clone()),
                    )
                    .child(
                        Button::new("role-retry-load")
                            .small()
                            .outline()
                            .label("Retry")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.load_role_details(window, cx);
                            })),
                    ),
            );
        }

        let warnings = self.form.warnings();
        if !warnings.is_empty() {
            container = container.child(
                v_flex()
                    .id("role-warning-banner")
                    .debug_selector(|| "role-warning-banner".to_string())
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .p_3()
                    .rounded(theme.radius)
                    .bg(theme.warning.opacity(0.12))
                    .border_1()
                    .border_color(theme.warning)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_start()
                            .child(
                                Icon::from(Lucide::TriangleAlert)
                                    .small()
                                    .text_color(theme.warning),
                            )
                            .child(v_flex().gap_1().children(warnings.into_iter().map(
                                |warning| div().text_xs().text_color(theme.warning).child(warning),
                            ))),
                    ),
            );
        }

        let mut errors = Vec::new();
        if let Some(error) = &self.apply_error {
            errors.push(error.clone());
        }
        if self.mode != RoleDialogMode::Inspect && self.form.is_dirty() {
            for error in self.form.field_errors() {
                if !errors.contains(&error.message) {
                    errors.push(error.message);
                }
            }
        }
        if !errors.is_empty() {
            container = container.child(
                v_flex()
                    .id("role-error-banner")
                    .debug_selector(|| "role-error-banner".to_string())
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .p_3()
                    .rounded(theme.radius)
                    .bg(theme.danger.opacity(0.1))
                    .border_1()
                    .border_color(theme.danger)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_start()
                            .child(
                                Icon::from(Lucide::TriangleAlert)
                                    .small()
                                    .text_color(theme.danger),
                            )
                            .child(v_flex().gap_1().children(errors.into_iter().map(|error| {
                                div().text_xs().text_color(theme.danger).child(error)
                            }))),
                    ),
            );
        }
        container.into_any_element()
    }
}

impl Focusable for RoleDialogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RoleDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let header = self.render_header(&theme, cx);
        let banners = self.render_banners(&theme, cx);
        let attributes = self.render_attributes(&theme, cx);
        let grants = self.render_grants(&theme, cx);
        let preview = self.render_preview(&theme, cx);

        v_flex()
            .id("role-dialog")
            .debug_selector(|| "role-dialog".to_string())
            .gap_3()
            .p_1()
            .w_full()
            .min_w_0()
            .child(header)
            .child(banners)
            .child(attributes)
            .child(grants)
            .child(preview)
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

fn section_label(label: &'static str, cx: &App) -> impl IntoElement {
    div()
        .text_xs()
        .font_semibold()
        .text_color(cx.theme().muted_foreground)
        .child(label)
}

fn target_slug(target: &GrantTarget) -> String {
    let raw = match target {
        GrantTarget::Database(name) => format!("db-{name}"),
        GrantTarget::Schema(name) => format!("schema-{name}"),
        GrantTarget::Table { schema, name } => format!("table-{schema}-{name}"),
        GrantTarget::Sequence { schema, name } => format!("sequence-{schema}-{name}"),
    };
    raw.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

fn target_label(target: &GrantTarget) -> String {
    match target {
        GrantTarget::Database(name) => name.clone(),
        GrantTarget::Schema(name) => name.clone(),
        GrantTarget::Table { schema, name } | GrantTarget::Sequence { schema, name } => {
            format!("{schema}.{name}")
        }
    }
}

fn target_kind_label(target: &GrantTarget) -> &'static str {
    match target {
        GrantTarget::Database(_) => "Database",
        GrantTarget::Schema(_) => "Schema",
        GrantTarget::Table { .. } => "Table",
        GrantTarget::Sequence { .. } => "Sequence",
    }
}

fn target_icon(target: &GrantTarget) -> Lucide {
    match target {
        GrantTarget::Database(_) => Lucide::Database,
        GrantTarget::Schema(_) => Lucide::Layers,
        GrantTarget::Table { .. } => Lucide::Table,
        GrantTarget::Sequence { .. } => Lucide::ListOrdered,
    }
}

/// Opens the role creation, modification or inspection dialog.
pub fn open_role_dialog(
    connection_id: Uuid,
    role: Option<String>,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_role_dialog_inner(connection_id, role, profiles, connections, window, cx).0
}

fn open_role_dialog_inner(
    connection_id: Uuid,
    role: Option<String>,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    window: &mut Window,
    cx: &mut App,
) -> (DialogId, Entity<RoleDialogView>) {
    let view =
        cx.new(|cx| RoleDialogView::new(connection_id, role, profiles, connections, window, cx));
    let dialog_view = view.clone();
    let dialog_id = window.open_dialog(cx, move |dialog, _window, cx| {
        let (title, apply_enabled, applying, apply_label) = dialog_view.read_with(cx, |view, _| {
            (
                view.dialog_title(),
                view.apply_enabled(),
                view.applying,
                view.apply_label(),
            )
        });
        let apply_view = dialog_view.clone();
        dialog
            .title(title)
            .w(px(840.))
            .child(dialog_view.clone())
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|button| {
                        button
                            .label("Cancel")
                            .debug_selector(|| "role-cancel".to_string())
                    }))
                    .child(
                        Button::new("role-apply")
                            .primary()
                            .debug_selector(|| "role-apply".to_string())
                            .label(apply_label)
                            .loading(applying)
                            .disabled(!apply_enabled)
                            .on_click(move |_, window, cx| {
                                apply_view.update(cx, |this, cx| this.apply(window, cx));
                            }),
                    ),
            )
    });
    view.update(cx, |this, _| this.dialog_id = Some(dialog_id));
    (dialog_id, view)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::Styled as _;
    use gpui_kit::component::Root;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, VisualTestContext,
        Window, div, px, size,
    };
    use kestrel_core::{
        AdminObjectKind, AdminObjectList, AuthMethod, ColumnMeta, ConnectionProfile,
        ConnectionProvider, CoreError, CoreResult, Environment, ExistingPrivilege, GrantTarget,
        InMemoryProfileStore, InMemorySecretStore, PasswordSql, Privilege, ProfileService,
        ProviderFactory, ProviderRegistry, QueryRequest, RoleAttributes, RoleChange, RoleDetails,
        RoleGrants, RoleInfo, RoleSpec, SecretKey, SecretStore, SequenceRef, ServiceKind,
        SqlAdminProvider, SqlProvider, TableRef, TabularResult,
    };
    use tokio::sync::Semaphore;
    use uuid::Uuid;

    use super::{
        RoleDialogMode, RoleFormData, RoleInputs, open_role_dialog_inner, role_change_sql,
    };
    use crate::connections::{ConnectionManager, ConnectionStatus};
    use crate::runtime::TokioRuntime;
    use crate::state::{AppServices, ProfilesModel};
    use crate::test_support::TestAiAssistant;

    struct Host;

    impl Render for Host {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size_full()
        }
    }

    #[derive(Clone)]
    enum ApplyOutcome {
        Ok,
        Err(String),
        CommitUnknown(String),
    }

    struct AdminCounters {
        applies: AtomicUsize,
        list_roles_calls: AtomicUsize,
        last_change: Mutex<Option<RoleChange>>,
        details: Mutex<std::collections::BTreeMap<(String, String), RoleDetails>>,
        apply_outcome: Mutex<ApplyOutcome>,
        apply_gate: Mutex<Option<Arc<Semaphore>>>,
        connect_attempts: Mutex<std::collections::BTreeMap<String, usize>>,
        failing_databases: Mutex<std::collections::BTreeSet<String>>,
    }

    impl AdminCounters {
        fn new() -> Self {
            Self {
                applies: AtomicUsize::new(0),
                list_roles_calls: AtomicUsize::new(0),
                last_change: Mutex::new(None),
                details: Mutex::new(std::collections::BTreeMap::new()),
                apply_outcome: Mutex::new(ApplyOutcome::Ok),
                apply_gate: Mutex::new(None),
                connect_attempts: Mutex::new(std::collections::BTreeMap::new()),
                failing_databases: Mutex::new(std::collections::BTreeSet::new()),
            }
        }

        fn fail_database(&self, database: &str) {
            self.failing_databases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(database.to_string());
        }

        fn record_connect(&self, database: &str) {
            let mut attempts = self
                .connect_attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *attempts.entry(database.to_string()).or_default() += 1;
        }

        fn connect_attempts(&self, database: &str) -> usize {
            self.connect_attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(database)
                .copied()
                .unwrap_or_default()
        }

        fn is_failing_database(&self, database: &str) -> bool {
            self.failing_databases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(database)
        }

        fn insert_details(&self, database: &str, details: RoleDetails) {
            self.details
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert((database.to_string(), details.role.name.clone()), details);
        }

        fn set_outcome(&self, outcome: ApplyOutcome) {
            *self
                .apply_outcome
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = outcome;
        }

        fn set_gate(&self, gate: Option<Arc<Semaphore>>) {
            *self
                .apply_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = gate;
        }

        fn applies(&self) -> usize {
            self.applies.load(Ordering::SeqCst)
        }

        fn list_roles_calls(&self) -> usize {
            self.list_roles_calls.load(Ordering::SeqCst)
        }
    }

    struct TestAdminProvider {
        profile: ConnectionProfile,
        counters: Arc<AdminCounters>,
    }

    #[async_trait]
    impl ConnectionProvider for TestAdminProvider {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            self.profile.kind
        }

        fn read_only(&self) -> bool {
            self.profile.read_only
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
            Some(self)
        }

        fn as_sql_admin(self: Arc<Self>) -> Option<Arc<dyn SqlAdminProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl SqlProvider for TestAdminProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["postgres".to_string(), "analytics".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(vec![TableRef {
                schema: Some("public".to_string()),
                name: "orders".to_string(),
                kind: "table".to_string(),
                row_estimate: None,
            }])
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }

        async fn list_sequences(&self, _schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
            Ok(vec![SequenceRef {
                schema: Some("public".to_string()),
                name: "orders_id_seq".to_string(),
                data_type: "bigint".to_string(),
                start_value: None,
                increment: None,
                current_value: None,
            }])
        }
    }

    #[async_trait]
    impl SqlAdminProvider for TestAdminProvider {
        fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
            &[AdminObjectKind::Roles]
        }

        async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
            if kind == AdminObjectKind::Roles {
                self.counters
                    .list_roles_calls
                    .fetch_add(1, Ordering::SeqCst);
            }
            Ok(AdminObjectList {
                objects: Vec::new(),
                partial: false,
            })
        }

        async fn role_details(&self, role: &str) -> CoreResult<RoleDetails> {
            let database = self
                .profile
                .database
                .clone()
                .unwrap_or_else(|| "postgres".to_string());
            self.counters
                .details
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(&(database, role.to_string()))
                .cloned()
                .ok_or_else(|| CoreError::Query(format!("role not found: {role}")))
        }

        async fn apply_role_change(&self, change: RoleChange) -> CoreResult<()> {
            self.counters.applies.fetch_add(1, Ordering::SeqCst);
            *self
                .counters
                .last_change
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(change);
            let gate = self
                .counters
                .apply_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if let Some(gate) = gate {
                let _permit = gate.acquire().await;
            }
            let outcome = self
                .counters
                .apply_outcome
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            match outcome {
                ApplyOutcome::Ok => Ok(()),
                ApplyOutcome::Err(message) => Err(CoreError::Query(message)),
                ApplyOutcome::CommitUnknown(message) => Err(CoreError::CommitUnknown(message)),
            }
        }
    }

    struct TestAdminFactory {
        counters: Arc<AdminCounters>,
    }

    #[async_trait]
    impl ProviderFactory for TestAdminFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            let database = profile
                .database
                .clone()
                .unwrap_or_else(|| "postgres".to_string());
            self.counters.record_connect(&database);
            if self.counters.is_failing_database(&database) {
                return Err(CoreError::Connection(format!(
                    "could not connect to database {database}"
                )));
            }
            Ok(Arc::new(TestAdminProvider {
                profile: profile.clone(),
                counters: self.counters.clone(),
            }))
        }
    }

    fn profile(environment: Environment) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "local",
            ServiceKind::Postgres,
            environment,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile.database = Some("postgres".to_string());
        profile
    }

    fn role_info(name: &str) -> RoleInfo {
        RoleInfo {
            name: name.to_string(),
            comment: Some("old comment".to_string()),
            attributes: RoleAttributes {
                can_login: true,
                connection_limit: 5,
                valid_until: Some("2030-01-01 00:00:00+00".to_string()),
                ..RoleAttributes::default()
            },
            is_system: false,
        }
    }

    fn table_target() -> GrantTarget {
        GrantTarget::Table {
            schema: "public".to_string(),
            name: "orders".to_string(),
        }
    }

    fn existing(
        grantable: bool,
        locked_by: Option<&str>,
        via_ownership: bool,
    ) -> ExistingPrivilege {
        ExistingPrivilege {
            grantable,
            locked_by: locked_by.map(str::to_string),
            via_ownership,
        }
    }

    fn role_details(name: &str, grants: RoleGrants, is_current_user: bool) -> RoleDetails {
        RoleDetails {
            role: role_info(name),
            member_of: vec!["readonly".to_string()],
            grants,
            server_version: 170_000,
            is_current_user,
        }
    }

    fn default_details(name: &str) -> RoleDetails {
        let grants = RoleGrants::from([(
            table_target(),
            std::collections::BTreeMap::from([(Privilege::Select, existing(false, None, false))]),
        )]);
        role_details(name, grants, false)
    }

    fn install_services(cx: &mut TestAppContext, counters: Arc<AdminCounters>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
            let profiles = Arc::new(ProfileService::new(
                Arc::new(InMemoryProfileStore::new()),
                secrets.clone(),
            ));
            let providers = ProviderRegistry::new();
            providers.register(Arc::new(TestAdminFactory { counters }));
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles,
                secrets,
                providers: Arc::new(providers),
                ai: Arc::new(TestAiAssistant::new()),
                startup_warning: None,
            });
        });
        cx.executor().allow_parking();
    }

    struct Harness {
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
    }

    type CapturedEntities = (Entity<ProfilesModel>, Entity<ConnectionManager>);

    fn build_window(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
    ) -> (Harness, &mut VisualTestContext) {
        let captured: Rc<RefCell<Option<CapturedEntities>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            *capture.borrow_mut() = Some((profiles.clone(), connections.clone()));
            let host = cx.new(|_| Host);
            Root::new(host, window, cx)
        });
        vcx.simulate_resize(size(px(1400.), px(1200.)));
        let (profiles, connections) = captured.borrow_mut().take().expect("window built entities");
        (
            Harness {
                profiles,
                connections,
            },
            vcx,
        )
    }

    fn wait_until(
        vcx: &mut VisualTestContext,
        mut condition: impl FnMut(&mut VisualTestContext) -> bool,
    ) {
        for _ in 0..600 {
            vcx.run_until_parked();
            if condition(vcx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for condition");
    }

    fn render(vcx: &mut VisualTestContext) {
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
    }

    fn click(vcx: &mut VisualTestContext, id: &'static str) {
        render(vcx);
        vcx.update(|window, cx| window.click(id, cx));
        vcx.run_until_parked();
    }

    fn set_input(
        view: &Entity<super::RoleDialogView>,
        vcx: &mut VisualTestContext,
        pick: fn(&RoleInputs) -> &Entity<gpui_kit::component::input::InputState>,
        value: &str,
    ) {
        vcx.update(|window, cx| {
            view.update(cx, |view, cx| {
                let input = pick(&view.inputs).clone();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
                view.sync_form(cx);
                cx.notify();
            });
        });
        vcx.run_until_parked();
    }

    fn open_role(
        harness: &Harness,
        vcx: &mut VisualTestContext,
        profile_id: Uuid,
        role: Option<String>,
    ) -> (
        gpui_kit::component::dialog::DialogId,
        Entity<super::RoleDialogView>,
    ) {
        let result = vcx.update(|window, cx| {
            open_role_dialog_inner(
                profile_id,
                role,
                harness.profiles.clone(),
                harness.connections.clone(),
                window,
                cx,
            )
        });
        render(vcx);
        result
    }

    #[test]
    fn form_preview_updates_and_never_exposes_raw_password() {
        let mut form = RoleFormData::from_new();
        assert_eq!(form.preview_sql(RoleDialogMode::Create), "-- No changes");
        form.name = "app".to_string();
        assert!(
            form.preview_sql(RoleDialogMode::Create)
                .contains("CREATE ROLE \"app\"")
        );
        form.attributes.can_login = true;
        assert!(form.preview_sql(RoleDialogMode::Create).contains("LOGIN"));
        form.password = "hunter2-secret".to_string();
        let preview = form.preview_sql(RoleDialogMode::Create);
        assert!(preview.contains("PASSWORD '********'"));
        assert!(!preview.contains("hunter2-secret"));
        assert!(form.warnings().is_empty());

        form.add_grant_target(table_target());
        assert!(!form.has_pending_grant_edits());
        assert!(!form.preview_sql(RoleDialogMode::Create).contains("GRANT"));
        form.toggle_privilege(&table_target(), Privilege::Select);
        let preview = form.preview_sql(RoleDialogMode::Create);
        assert!(preview.contains("GRANT SELECT ON TABLE \"public\".\"orders\" TO \"app\""));
        assert!(!preview.contains("hunter2-secret"));
        assert!(form.has_pending_grant_edits());

        let change = form.to_change().expect("valid form");
        assert!(change.password.is_some());
        let sql = role_change_sql(&change, PasswordSql::Redacted).expect("sql");
        assert!(
            sql.iter()
                .all(|statement| !statement.contains("hunter2-secret"))
        );
        let debug = format!("{form:?}");
        assert!(!debug.contains("hunter2-secret"));
    }

    #[test]
    fn form_hydrates_details_warns_and_ignores_locked_and_owned_grants() {
        let grants = RoleGrants::from([(
            table_target(),
            std::collections::BTreeMap::from([
                (Privilege::Select, existing(false, None, false)),
                (Privilege::Update, existing(false, Some("readonly"), false)),
                (Privilege::Delete, existing(true, None, true)),
            ]),
        )]);
        let details = role_details("app", grants, true);
        let mut form = RoleFormData::from_details(details.clone());
        assert_eq!(form.name, "app");
        assert_eq!(form.comment.as_deref(), Some("old comment"));
        assert_eq!(form.connection_limit_text, "5");
        assert_eq!(form.valid_until_text, "2030-01-01 00:00:00+00");
        assert!(form.grants[&table_target()].contains(&Privilege::Select));
        assert!(form.grants[&table_target()].contains(&Privilege::Update));
        assert!(!form.grants[&table_target()].contains(&Privilege::Delete));
        assert!(!form.is_dirty());
        assert!(!form.has_pending_grant_edits());
        assert_eq!(
            form.locked_by(&table_target(), Privilege::Update),
            Some("readonly")
        );
        assert!(
            form.preview_sql(RoleDialogMode::Inspect)
                .contains("CREATE ROLE \"app\"")
        );
        assert!(!form.preview_sql(RoleDialogMode::Inspect).contains("DELETE"));

        // Locked chips cannot be toggled.
        form.toggle_privilege(&table_target(), Privilege::Update);
        assert!(form.grants[&table_target()].contains(&Privilege::Update));
        assert!(!form.has_pending_grant_edits());

        form.toggle_privilege(&table_target(), Privilege::Select);
        assert!(form.has_pending_grant_edits());
        assert!(
            form.preview_sql(RoleDialogMode::Modify)
                .contains("REVOKE SELECT ON TABLE \"public\".\"orders\" FROM \"app\"")
        );

        // Current user attribute removal warnings and rename warning.
        form.attributes.can_login = false;
        form.attributes.superuser = true;
        let details_super = {
            let mut details = details.clone();
            details.role.attributes.superuser = true;
            details
        };
        let mut warned = RoleFormData::from_details(details_super);
        warned.attributes.can_login = false;
        warned.attributes.superuser = false;
        let warnings = warned.warnings();
        assert!(warnings.iter().any(|warning| warning.contains("LOGIN")));
        assert!(warnings.iter().any(|warning| warning.contains("SUPERUSER")));
        warned.name = "renamed".to_string();
        assert!(
            warned
                .warnings()
                .iter()
                .any(|warning| warning.contains("MD5 passwords"))
        );
        warned.password = "new-password".to_string();
        assert!(
            !warned
                .warnings()
                .iter()
                .any(|warning| warning.contains("MD5 passwords"))
        );
    }

    #[test]
    fn form_validates_connection_limit_and_clears_empty_fields() {
        let mut form = RoleFormData::from_new();
        form.name = "app".to_string();
        form.connection_limit_text = "not-a-number".to_string();
        let errors = form.to_change().unwrap_err();
        assert!(errors.iter().any(|error| error.field == "connection_limit"));
        assert!(
            form.field_errors()
                .iter()
                .any(|error| error.field == "connection_limit")
        );
        form.connection_limit_text = "-1".to_string();
        form.comment = Some("   ".to_string());
        form.valid_until_text = "   ".to_string();
        let change = form.to_change().expect("valid form");
        assert_eq!(change.desired.comment, None);
        assert_eq!(change.desired.attributes.valid_until, None);
        assert_eq!(change.password, None);
    }

    #[gpui_kit::test]
    fn inspect_mode_disables_inputs_and_apply_but_copy_sql_works(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        counters.insert_details("postgres", default_details("app"));
        install_services(cx, counters.clone());
        let mut profile = profile(Environment::Dev);
        profile.read_only = true;
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, Some("app".to_string()));
        wait_until(vcx, |vcx| view.read_with(vcx, |view, _| view.hydrated));
        render(vcx);

        let (mode, apply_enabled, inputs_disabled) = view.read_with(vcx, |view, _| {
            (view.mode(), view.apply_enabled(), view.inputs_disabled())
        });
        assert_eq!(mode, RoleDialogMode::Inspect);
        assert!(!apply_enabled);
        assert!(inputs_disabled);
        assert!(
            vcx.debug_bounds("role-read-only-pill").is_some(),
            "inspect mode shows the read-only pill"
        );
        assert!(vcx.debug_bounds("role-dialog").is_some());
        let name_input_disabled = view.read_with(vcx, |view, cx| {
            view.inputs.name.read(cx).presentation().is_disabled()
        });
        assert!(name_input_disabled, "name input is disabled");

        click(vcx, "role-copy-sql");
        let clipboard = vcx
            .update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .expect("clipboard text");
        assert!(clipboard.contains("CREATE ROLE \"app\""), "{clipboard}");
        assert!(clipboard.contains("GRANT SELECT"), "{clipboard}");
        assert!(clipboard.contains(";"), "{clipboard}");

        // The disabled Apply button cannot start an apply.
        vcx.update(|window, cx| window.click("role-apply", cx));
        vcx.run_until_parked();
        assert_eq!(counters.applies(), 0);
    }

    #[gpui_kit::test]
    fn prod_role_change_requires_confirmation_and_cancel_makes_no_apply(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        install_services(cx, counters.clone());
        let mut profile = profile(Environment::Prod);
        profile.read_only = false;
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, None);
        set_input(&view, vcx, |inputs| &inputs.name, "new_role");
        set_input(&view, vcx, |inputs| &inputs.password, "super-secret");
        assert!(view.read_with(vcx, |view, _| view.apply_enabled()));

        click(vcx, "role-apply");
        render(vcx);
        assert!(
            vcx.debug_bounds("prod-query-confirm-dialog").is_some(),
            "production confirmation opens"
        );
        assert!(
            vcx.debug_bounds("role-dialog").is_some(),
            "role dialog stays open underneath"
        );
        assert_eq!(counters.applies(), 0);

        click(vcx, "prod-query-cancel");
        render(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        assert!(vcx.debug_bounds("role-dialog").is_some());
        assert_eq!(counters.applies(), 0, "cancelling makes zero apply calls");
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));

        click(vcx, "role-apply");
        render(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        click(vcx, "prod-query-confirm");
        click(vcx, "prod-query-execute");
        wait_until(vcx, |_| counters.applies() == 1);
        wait_until(vcx, |vcx| {
            !vcx.update(|window, cx| window.has_active_dialog(cx))
        });
        assert_eq!(
            counters.applies(),
            1,
            "confirming makes exactly one apply call"
        );
        let change = counters
            .last_change
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .expect("captured change");
        assert_eq!(change.desired.name, "new_role");
        assert_eq!(
            change.password.as_ref().map(|password| password.expose()),
            Some("super-secret")
        );
    }

    #[gpui_kit::test]
    fn prod_confirmation_cancels_when_profile_mutates(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        install_services(cx, counters.clone());
        let mut profile = profile(Environment::Prod);
        profile.read_only = false;
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, None);
        set_input(&view, vcx, |inputs| &inputs.name, "new_role");

        // Mutate read_only while the production confirmation is open.
        click(vcx, "role-apply");
        render(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        harness.profiles.update(vcx, |model, cx| {
            if let Some(profile) = model.profiles.iter_mut().find(|p| p.id == profile_id) {
                profile.read_only = true;
            }
            cx.notify();
        });
        vcx.run_until_parked();
        click(vcx, "prod-query-confirm");
        click(vcx, "prod-query-execute");
        render(vcx);
        assert_eq!(counters.applies(), 0);
        assert!(vcx.debug_bounds("role-dialog").is_some());
        assert!(view.read_with(vcx, |view, _| {
            view.apply_error
                .as_deref()
                .is_some_and(|error| error.contains("read-only"))
        }));

        // Restore the profile, then mutate the host while confirming.
        harness.profiles.update(vcx, |model, cx| {
            if let Some(profile) = model.profiles.iter_mut().find(|p| p.id == profile_id) {
                profile.read_only = false;
            }
            cx.notify();
        });
        view.update(vcx, |view, cx| {
            view.apply_error = None;
            cx.notify();
        });
        vcx.run_until_parked();
        click(vcx, "role-apply");
        render(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        harness.profiles.update(vcx, |model, cx| {
            if let Some(profile) = model.profiles.iter_mut().find(|p| p.id == profile_id) {
                profile.host = "other.example".to_string();
            }
            cx.notify();
        });
        vcx.run_until_parked();
        click(vcx, "prod-query-confirm");
        click(vcx, "prod-query-execute");
        render(vcx);
        assert_eq!(counters.applies(), 0);
        assert!(vcx.debug_bounds("role-dialog").is_some());
        assert!(view.read_with(vcx, |view, _| {
            view.apply_error
                .as_deref()
                .is_some_and(|error| error.contains("cancelled"))
        }));
    }

    #[gpui_kit::test]
    fn apply_error_keeps_dialog_and_edits_intact(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        counters.insert_details("postgres", default_details("app"));
        counters.set_outcome(ApplyOutcome::Err("boom".to_string()));
        install_services(cx, counters.clone());
        let profile = profile(Environment::Dev);
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, Some("app".to_string()));
        wait_until(vcx, |vcx| view.read_with(vcx, |view, _| view.hydrated));

        set_input(&view, vcx, |inputs| &inputs.comment, "edited comment");
        set_input(&view, vcx, |inputs| &inputs.password, "kept-secret");
        click(vcx, "role-apply");
        wait_until(vcx, |vcx| {
            counters.applies() == 1 && !view.read_with(vcx, |view, _| view.applying)
        });
        render(vcx);
        assert!(vcx.debug_bounds("role-dialog").is_some());
        assert!(vcx.update(|window, cx| window.has_active_dialog(cx)));
        assert!(vcx.debug_bounds("role-error-banner").is_some());
        let (comment, password, apply_error) = view.read_with(vcx, |view, _| {
            (
                view.form().comment.clone(),
                view.form().password.clone(),
                view.apply_error.clone(),
            )
        });
        assert_eq!(comment.as_deref(), Some("edited comment"));
        assert_eq!(password, "kept-secret");
        assert!(
            apply_error
                .as_deref()
                .is_some_and(|error| error.contains("boom"))
        );
    }

    #[gpui_kit::test]
    fn apply_success_refreshes_roles_even_when_dialog_closed_mid_apply(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        counters.insert_details("postgres", default_details("app"));
        let gate = Arc::new(Semaphore::new(0));
        counters.set_gate(Some(gate.clone()));
        install_services(cx, counters.clone());
        let profile = profile(Environment::Dev);
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (dialog_id, view) = open_role(&harness, vcx, profile_id, Some("app".to_string()));
        wait_until(vcx, |vcx| view.read_with(vcx, |view, _| view.hydrated));
        set_input(&view, vcx, |inputs| &inputs.comment, "applied comment");

        click(vcx, "role-apply");
        wait_until(vcx, |_| counters.applies() == 1);
        vcx.update(|window, cx| window.close_dialog_by_id(dialog_id, cx));
        render(vcx);
        drop(view);
        gate.add_permits(1);
        wait_until(vcx, |_| counters.list_roles_calls() > 0);

        let loaded = harness.connections.read_with(vcx, |manager, _| {
            manager
                .catalog(profile_id)
                .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                .is_some()
        });
        assert!(loaded, "Roles catalog entry was refreshed");
        assert!(
            harness
                .connections
                .read_with(vcx, |manager, _| manager.status(profile_id))
                == ConnectionStatus::Ready
        );
    }

    #[gpui_kit::test]
    fn commit_unknown_error_also_refreshes_roles(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        counters.insert_details("postgres", default_details("app"));
        counters.set_outcome(ApplyOutcome::CommitUnknown("lost".to_string()));
        install_services(cx, counters.clone());
        let profile = profile(Environment::Dev);
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, Some("app".to_string()));
        wait_until(vcx, |vcx| view.read_with(vcx, |view, _| view.hydrated));
        set_input(&view, vcx, |inputs| &inputs.comment, "edited");
        click(vcx, "role-apply");
        wait_until(vcx, |_| {
            counters.applies() == 1 && counters.list_roles_calls() > 0
        });
        assert!(view.read_with(vcx, |view, _| {
            view.apply_error
                .as_deref()
                .is_some_and(|error| error.contains("commit outcome unknown"))
        }));
    }

    #[gpui_kit::test]
    fn database_selector_locks_while_grant_edits_are_pending(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        counters.insert_details("postgres", default_details("app"));
        let analytics_grants = RoleGrants::from([(
            table_target(),
            std::collections::BTreeMap::from([(Privilege::Select, existing(false, None, false))]),
        )]);
        counters.insert_details("analytics", role_details("app", analytics_grants, false));
        install_services(cx, counters.clone());
        let profile = profile(Environment::Dev);
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, Some("app".to_string()));
        wait_until(vcx, |vcx| {
            view.read_with(vcx, |view, _| {
                view.hydrated && view.databases.iter().any(|db| db == "analytics")
            })
        });
        render(vcx);

        click(vcx, "role-db-analytics");
        wait_until(vcx, |vcx| {
            view.read_with(vcx, |view, _| {
                view.selected_database.as_deref() == Some("analytics")
                    && !view.loading_details
                    && view.form.grants.contains_key(&table_target())
            })
        });
        render(vcx);
        assert!(!view.read_with(vcx, |view, _| view.form.has_pending_grant_edits()));

        click(vcx, "role-chip-table-public-orders-insert");
        assert!(view.read_with(vcx, |view, _| view.form.has_pending_grant_edits()));

        // The database selector is disabled while grant edits are pending.
        click(vcx, "role-db-postgres");
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected_database.clone()),
            Some("analytics".to_string())
        );

        // Reverting the grant edit unlocks the selector again.
        click(vcx, "role-chip-table-public-orders-insert");
        assert!(!view.read_with(vcx, |view, _| view.form.has_pending_grant_edits()));
        click(vcx, "role-db-postgres");
        wait_until(vcx, |vcx| {
            view.read_with(vcx, |view, _| {
                view.selected_database.as_deref() == Some("postgres")
            })
        });
    }

    #[gpui_kit::test]
    fn add_grant_picker_adds_target_from_database_catalog(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        install_services(cx, counters);
        let profile = profile(Environment::Dev);
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, None);
        set_input(&view, vcx, |inputs| &inputs.name, "app");

        click(vcx, "role-add-grant");
        render(vcx);
        assert!(vcx.debug_bounds("role-grant-picker").is_some());
        wait_until(vcx, |vcx| {
            harness.connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(profile_id)
                    .and_then(|catalog| catalog.tables(Some("postgres"), None))
                    .is_some_and(crate::connections::Loadable::is_loaded)
                    && manager
                        .catalog(profile_id)
                        .and_then(|catalog| catalog.sequences(Some("postgres")))
                        .is_some_and(crate::connections::Loadable::is_loaded)
            })
        });
        render(vcx);
        assert!(vcx.debug_bounds("role-pick-table-public-orders").is_some());
        click(vcx, "role-pick-table-public-orders");
        assert!(view.read_with(vcx, |view, _| {
            view.form.grants.contains_key(&table_target())
        }));
        assert!(!view.read_with(vcx, |view, _| view.picker_open));
        let preview = view.read_with(vcx, |view, _| view.form.preview_sql(RoleDialogMode::Create));
        assert!(preview.contains("CREATE ROLE \"app\""));
        assert!(!preview.contains("GRANT"));
        view.update(vcx, |view, cx| {
            view.form
                .toggle_privilege(&table_target(), Privilege::Insert);
            cx.notify();
        });
        assert!(view.read_with(vcx, |view, _| view.apply_enabled()));
        let preview = view.read_with(vcx, |view, _| view.form.preview_sql(RoleDialogMode::Create));
        assert!(preview.contains("GRANT INSERT ON TABLE \"public\".\"orders\""));
    }

    #[gpui_kit::test]
    fn failed_picker_database_connect_does_not_loop(cx: &mut TestAppContext) {
        let counters = Arc::new(AdminCounters::new());
        counters.fail_database("analytics");
        install_services(cx, counters.clone());
        let profile = profile(Environment::Dev);
        let profile_id = profile.id;
        let (harness, vcx) = build_window(cx, profile);
        let (_, view) = open_role(&harness, vcx, profile_id, None);
        wait_until(vcx, |vcx| {
            harness.connections.read_with(vcx, |manager, _| {
                manager.database_status(profile_id, "postgres") == ConnectionStatus::Ready
            }) && view.read_with(vcx, |view, _| {
                view.databases.iter().any(|db| db == "analytics")
            })
        });
        render(vcx);

        click(vcx, "role-add-grant");
        render(vcx);
        assert!(vcx.debug_bounds("role-grant-picker").is_some());

        click(vcx, "role-db-analytics");
        wait_until(vcx, |vcx| {
            harness.connections.read_with(vcx, |manager, _| {
                matches!(
                    manager.database_status(profile_id, "analytics"),
                    ConnectionStatus::Failed(_)
                )
            }) && view.read_with(vcx, |view, _| view.picker_error.is_some())
        });
        for _ in 0..10 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(2));
        }
        render(vcx);
        assert!(vcx.debug_bounds("role-picker-error").is_some());
        assert_eq!(counters.connect_attempts("analytics"), 1);
    }

    #[test]
    fn target_and_privilege_ids_are_stable() {
        let target = table_target();
        assert_eq!(super::target_slug(&target), "table-public-orders");
        assert_eq!(super::target_label(&target), "public.orders");
        assert_eq!(super::target_kind_label(&target), "Table");
        let database = GrantTarget::Database("app-db".to_string());
        assert_eq!(super::target_slug(&database), "db-app-db");
        assert_eq!(super::target_label(&database), "app-db");
        let schema = GrantTarget::Schema("public".to_string());
        assert_eq!(super::target_slug(&schema), "schema-public");
        assert_eq!(super::target_label(&schema), "public");
        let sequence = GrantTarget::Sequence {
            schema: "public".to_string(),
            name: "orders_id_seq".to_string(),
        };
        assert_eq!(
            super::target_slug(&sequence),
            "sequence-public-orders-id-seq"
        );
        assert_eq!(super::target_label(&sequence), "public.orders_id_seq");
    }

    #[test]
    fn role_spec_helpers_roundtrip() {
        let details = default_details("app");
        let form = RoleFormData::from_details(details.clone());
        let change = form.to_change().expect("hydrated form is valid");
        assert_eq!(change.original, Some(details));
        assert_eq!(change.desired.name, "app");
        assert_eq!(change.password, None);
        let spec: RoleSpec = change.desired;
        assert_eq!(spec.attributes.connection_limit, 5);
        assert_eq!(spec.grants.len(), 1);
    }
}
