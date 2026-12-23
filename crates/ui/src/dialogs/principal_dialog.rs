//! Read-only inspector for SQL Server server and database principals.
//!
//! The dialog loads [`PrincipalDetails`] asynchronously through the session's
//! [`SqlAdminProvider`](kestrel_core::SqlAdminProvider) and renders the principal attributes,
//! role memberships and direct permissions. It never mutates anything.

use gpui_kit::component::button::Button;
use gpui_kit::component::dialog::{DialogClose, DialogFooter, DialogId};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{AdminObjectKind, PrincipalDetails, PrincipalInfo, PrincipalPermission};
use uuid::Uuid;

use crate::connections::{ConnectionEvent, ConnectionManager, ConnectionStatus};
use crate::icons::Lucide;
use crate::runtime;

/// Async load state of the principal details.
#[derive(Debug, Clone)]
enum PrincipalLoadState {
    /// A request is in flight or waiting for the connection.
    Loading,
    /// Details were loaded successfully.
    Loaded(PrincipalDetails),
    /// The last load failed.
    Failed(String),
}

/// Dialog view showing a read-only inspector for one server or database principal.
pub struct PrincipalDialogView {
    connection_id: Uuid,
    database: Option<String>,
    kind: AdminObjectKind,
    principal: PrincipalInfo,
    connections: Entity<ConnectionManager>,
    state: PrincipalLoadState,
    generation: u64,
    in_flight: bool,
    _subscriptions: Vec<Subscription>,
}

impl PrincipalDialogView {
    /// Builds the inspector and starts loading the principal details.
    pub fn new(
        connection_id: Uuid,
        database: Option<String>,
        kind: AdminObjectKind,
        principal: PrincipalInfo,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            connection_id,
            database,
            kind,
            principal,
            connections: connections.clone(),
            state: PrincipalLoadState::Loading,
            generation: 0,
            in_flight: false,
            _subscriptions: Vec::new(),
        };
        this._subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, _, cx| {
                let relevant = match event {
                    ConnectionEvent::StateChanged(id) => *id == this.connection_id,
                    ConnectionEvent::CatalogChanged(id, _) => *id == this.connection_id,
                };
                if relevant {
                    this.on_connection_event(cx);
                }
            },
        ));
        this.start_load(cx);
        this
    }

    /// Re-evaluates a loading request when the session state changes.
    fn on_connection_event(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, PrincipalLoadState::Loading) {
            return;
        }
        let provider_ready = self
            .connections
            .read(cx)
            .sql_admin_for_database(self.connection_id, self.database.as_deref())
            .is_some();
        if provider_ready {
            if !self.in_flight {
                self.start_load(cx);
            }
            return;
        }
        let status = match &self.database {
            Some(database) => self
                .connections
                .read(cx)
                .database_status(self.connection_id, database),
            None => self.connections.read(cx).status(self.connection_id),
        };
        match status {
            ConnectionStatus::Failed(message) => {
                self.in_flight = false;
                self.state = PrincipalLoadState::Failed(message);
            }
            ConnectionStatus::Ready => {
                self.in_flight = false;
                self.state = PrincipalLoadState::Failed(
                    "Principal inspection is not supported by this connection.".to_string(),
                );
            }
            ConnectionStatus::Idle | ConnectionStatus::Connecting => {}
        }
        cx.notify();
    }

    /// Starts (or retries) loading the details of the inspected principal.
    fn start_load(&mut self, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.state = PrincipalLoadState::Loading;
        self.in_flight = false;

        let provider = self
            .connections
            .read(cx)
            .sql_admin_for_database(self.connection_id, self.database.as_deref());
        let Some(provider) = provider else {
            let status = match &self.database {
                Some(database) => self
                    .connections
                    .read(cx)
                    .database_status(self.connection_id, database),
                None => self.connections.read(cx).status(self.connection_id),
            };
            match status {
                ConnectionStatus::Ready => {
                    self.state = PrincipalLoadState::Failed(
                        "Principal inspection is not supported by this connection.".to_string(),
                    );
                    cx.notify();
                    return;
                }
                ConnectionStatus::Failed(message) => {
                    self.state = PrincipalLoadState::Failed(message);
                    cx.notify();
                    return;
                }
                ConnectionStatus::Idle | ConnectionStatus::Connecting => {
                    self.ensure_connected(cx);
                    cx.notify();
                    return;
                }
            }
        };

        self.in_flight = true;
        let kind = self.kind;
        let name = self.principal.name.clone();
        let task = runtime::spawn_io(
            cx,
            async move { provider.principal_details(kind, &name).await },
        );
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.in_flight = false;
                this.state = match result {
                    Ok(details) => PrincipalLoadState::Loaded(details),
                    Err(err) => PrincipalLoadState::Failed(err.to_string()),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Retries a failed load and reopens an idle/failed connection.
    fn retry(&mut self, cx: &mut Context<Self>) {
        self.ensure_connected(cx);
        self.start_load(cx);
    }

    /// Ensures the session that serves the inspected principal is connected.
    fn ensure_connected(&mut self, cx: &mut Context<Self>) {
        let connection_id = self.connection_id;
        let database = self.database.clone();
        self.connections.update(cx, |manager, cx| {
            if let Some(database) = database {
                manager.ensure_database_connected(connection_id, database, cx);
            } else {
                manager.ensure_connected(connection_id, cx);
            }
        });
    }

    /// Details currently loaded, if any.
    pub fn details(&self) -> Option<&PrincipalDetails> {
        match &self.state {
            PrincipalLoadState::Loaded(details) => Some(details),
            PrincipalLoadState::Loading | PrincipalLoadState::Failed(_) => None,
        }
    }

    /// Whether the last load failed.
    pub fn error_message(&self) -> Option<&str> {
        match &self.state {
            PrincipalLoadState::Failed(message) => Some(message),
            PrincipalLoadState::Loading | PrincipalLoadState::Loaded(_) => None,
        }
    }

    fn render_attributes(&self, theme: &gpui_kit::component::Theme) -> impl IntoElement {
        let principal = &self.principal;
        let status = if principal.is_disabled {
            "Disabled"
        } else {
            "Enabled"
        };
        let status_color = if principal.is_disabled {
            theme.danger
        } else {
            theme.success
        };
        let rows = [
            (
                "Type",
                principal.type_desc.clone(),
                None,
                "principal-attr-type",
            ),
            (
                "Default Database",
                principal
                    .default_database
                    .clone()
                    .unwrap_or_else(|| "—".to_string()),
                None,
                "principal-attr-default-database",
            ),
            (
                "Default Schema",
                principal
                    .default_schema
                    .clone()
                    .unwrap_or_else(|| "—".to_string()),
                None,
                "principal-attr-default-schema",
            ),
            (
                "Mapped Login",
                principal
                    .login_name
                    .clone()
                    .unwrap_or_else(|| "—".to_string()),
                None,
                "principal-attr-mapped-login",
            ),
            (
                "Owner",
                principal.owner.clone().unwrap_or_else(|| "—".to_string()),
                None,
                "principal-attr-owner",
            ),
            (
                "Status",
                status.to_string(),
                Some(status_color),
                "principal-attr-status",
            ),
        ];

        v_flex()
            .id("principal-attributes")
            .debug_selector(|| "principal-attributes".to_string())
            .w_full()
            .min_w_0()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.25))
            .border_1()
            .border_color(theme.border)
            .child(section_heading("Attributes", theme))
            .children(rows.into_iter().map(|(label, value, color, selector)| {
                h_flex()
                    .debug_selector(move || selector.to_string())
                    .w_full()
                    .min_w_0()
                    .items_start()
                    .gap_3()
                    .child(
                        div()
                            .w(px(150.))
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(color.unwrap_or(theme.foreground))
                            .child(value),
                    )
            }))
    }

    fn render_members(
        details: &PrincipalDetails,
        theme: &gpui_kit::component::Theme,
    ) -> impl IntoElement {
        let mut section = v_flex()
            .id("principal-members")
            .debug_selector(|| "principal-members".to_string())
            .w_full()
            .min_w_0()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.25))
            .border_1()
            .border_color(theme.border)
            .child(section_heading("Member of", theme));
        if details.member_of.is_empty() {
            section = section.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No memberships."),
            );
        } else {
            section = section.child(
                h_flex().flex_wrap().gap_1().children(
                    details
                        .member_of
                        .iter()
                        .cloned()
                        .map(|role| Tag::secondary().small().child(role)),
                ),
            );
        }
        section
    }

    fn render_permissions(
        details: &PrincipalDetails,
        theme: &gpui_kit::component::Theme,
    ) -> impl IntoElement {
        let mut list = v_flex()
            .id("principal-permissions")
            .debug_selector(|| "principal-permissions".to_string())
            .w_full()
            .min_w_0()
            .gap_2();
        if details.permissions.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("No direct permissions."),
            );
        } else {
            list = list.child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().w(px(76.)).flex_shrink_0().child("State"))
                    .child(div().w(px(150.)).flex_shrink_0().child("Permission"))
                    .child(div().w(px(90.)).flex_shrink_0().child("Class"))
                    .child(div().flex_1().min_w_0().child("Securable")),
            );
            for (index, permission) in details.permissions.iter().enumerate() {
                list = list.child(permission_row(index, permission, theme));
            }
        }
        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .p_3()
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.25))
            .border_1()
            .border_color(theme.border)
            .child(section_heading("Permissions", theme))
            .child(
                div()
                    .id("principal-permissions-list")
                    .w_full()
                    .min_w_0()
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .child(list),
            )
    }
}

/// Classification of a permission state for badge styling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionStateKind {
    /// `DENY` — rendered with the danger/destructive badge.
    Deny,
    /// `GRANT` — rendered with a subtle success badge.
    Grant,
    /// Any other state.
    Other,
}

/// Classifies a permission state string for badge presentation.
pub fn permission_state_kind(state: &str) -> PermissionStateKind {
    match state.trim().to_ascii_uppercase().as_str() {
        "DENY" => PermissionStateKind::Deny,
        "GRANT" => PermissionStateKind::Grant,
        _ => PermissionStateKind::Other,
    }
}

fn permission_row(
    index: usize,
    permission: &PrincipalPermission,
    theme: &gpui_kit::component::Theme,
) -> impl IntoElement {
    let kind = permission_state_kind(&permission.state);
    let state_selector = match kind {
        PermissionStateKind::Deny => format!("principal-permission-deny-{index}"),
        PermissionStateKind::Grant => format!("principal-permission-grant-{index}"),
        PermissionStateKind::Other => format!("principal-permission-state-{index}"),
    };
    let badge = match kind {
        PermissionStateKind::Deny => div()
            .debug_selector(move || state_selector.clone())
            .child(Tag::danger().small().child(permission.state.clone())),
        PermissionStateKind::Grant => div().debug_selector(move || state_selector.clone()).child(
            Tag::success()
                .small()
                .outline()
                .child(permission.state.clone()),
        ),
        PermissionStateKind::Other => div()
            .debug_selector(move || state_selector.clone())
            .child(Tag::secondary().small().child(permission.state.clone())),
    };
    h_flex()
        .id(("principal-permission", index))
        .debug_selector(move || format!("principal-permission-{index}"))
        .w_full()
        .min_w_0()
        .items_center()
        .gap_2()
        .p_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.15))
        .child(div().w(px(76.)).flex_shrink_0().child(badge))
        .child(
            div()
                .w(px(150.))
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.foreground)
                .child(permission.permission.clone()),
        )
        .child(
            div()
                .w(px(90.))
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(permission.class.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .text_color(theme.foreground)
                .child(
                    permission
                        .securable
                        .clone()
                        .unwrap_or_else(|| "—".to_string()),
                ),
        )
}

fn section_heading(label: &'static str, theme: &gpui_kit::component::Theme) -> impl IntoElement {
    div()
        .text_xs()
        .font_semibold()
        .text_color(theme.muted_foreground)
        .child(label)
}

fn principal_heading(principal: &PrincipalInfo) -> AnyElement {
    let name = principal.name.clone();
    let type_desc = principal.type_desc.clone();
    let is_disabled = principal.is_disabled;
    let is_fixed = principal.is_fixed;
    h_flex()
        .min_w_0()
        .gap_2()
        .items_center()
        .child(Icon::from(Lucide::User).small())
        .child(div().font_semibold().child(format!("Principal — {name}")))
        .child(
            div()
                .debug_selector(|| "principal-type-badge".to_string())
                .child(Tag::secondary().small().child(type_desc)),
        )
        .when(is_disabled, |this| {
            this.child(
                div()
                    .debug_selector(|| "principal-disabled-badge".to_string())
                    .child(Tag::danger().small().child("DISABLED")),
            )
        })
        .when(is_fixed, |this| {
            this.child(
                div()
                    .debug_selector(|| "principal-fixed-badge".to_string())
                    .child(Tag::warning().small().outline().child("FIXED")),
            )
        })
        .into_any_element()
}

impl Render for PrincipalDialogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let attributes = self.render_attributes(&theme);
        let body: AnyElement = match &self.state {
            PrincipalLoadState::Loading => h_flex()
                .id("principal-loading")
                .debug_selector(|| "principal-loading".to_string())
                .w_full()
                .items_center()
                .justify_center()
                .gap_2()
                .py_6()
                .child(Spinner::new().xsmall())
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Loading principal details…"),
                )
                .into_any_element(),
            PrincipalLoadState::Failed(message) => v_flex()
                .id("principal-error")
                .debug_selector(|| "principal-error".to_string())
                .w_full()
                .items_center()
                .gap_2()
                .py_6()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.danger)
                        .child(message.clone()),
                )
                .child(
                    Button::new("principal-retry")
                        .small()
                        .outline()
                        .label("Retry")
                        .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                )
                .into_any_element(),
            PrincipalLoadState::Loaded(details) => v_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .child(Self::render_members(details, &theme))
                .child(Self::render_permissions(details, &theme))
                .into_any_element(),
        };

        v_flex()
            .id("principal-dialog")
            .debug_selector(|| "principal-dialog".to_string())
            .gap_3()
            .p_1()
            .w_full()
            .min_w_0()
            .child(attributes)
            .child(body)
    }
}

/// Opens the read-only principal inspector.
#[allow(clippy::too_many_arguments)]
pub fn open_principal_dialog(
    connection_id: Uuid,
    database: Option<String>,
    kind: AdminObjectKind,
    principal: PrincipalInfo,
    connections: Entity<ConnectionManager>,
    window: &mut Window,
    cx: &mut App,
) -> DialogId {
    open_principal_dialog_inner(
        connection_id,
        database,
        kind,
        principal,
        connections,
        window,
        cx,
    )
    .0
}

#[allow(clippy::too_many_arguments)]
fn open_principal_dialog_inner(
    connection_id: Uuid,
    database: Option<String>,
    kind: AdminObjectKind,
    principal: PrincipalInfo,
    connections: Entity<ConnectionManager>,
    window: &mut Window,
    cx: &mut App,
) -> (DialogId, Entity<PrincipalDialogView>) {
    let principal_for_title = principal.clone();
    let view = cx.new(|cx| {
        PrincipalDialogView::new(
            connection_id,
            database,
            kind,
            principal,
            connections,
            window,
            cx,
        )
    });
    let dialog_view = view.clone();
    let dialog_id = window.open_dialog(cx, move |dialog, _window, _cx| {
        dialog
            .title(principal_heading(&principal_for_title))
            .w(px(620.))
            .child(dialog_view.clone())
            .footer(
                DialogFooter::new().child(DialogClose::new().trigger(|button| {
                    button
                        .label("Close")
                        .debug_selector(|| "principal-close".to_string())
                })),
            )
    });
    (dialog_id, view)
}

#[cfg(test)]
mod tests {
    use super::permission_state_kind;
    use crate::connections::ConnectionManager;
    use crate::runtime::TokioRuntime;
    use crate::state::AppServices;
    use crate::test_support::TestAiAssistant;
    use async_trait::async_trait;
    use gpui_kit::Styled as _;
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext, div, px, size};
    use kestrel_core::{
        AdminObjectKind, AdminObjectList, AuthMethod, ConnectionProfile, ConnectionProvider,
        CoreError, CoreResult, Environment, InMemoryProfileStore, InMemorySecretStore,
        PrincipalDetails, PrincipalInfo, PrincipalPermission, ProfileService, ProviderFactory,
        ProviderRegistry, QueryRequest, SecretKey, SecretStore, ServiceKind, SqlAdminProvider,
        SqlProvider, TabularResult,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use uuid::Uuid;

    struct Host;

    impl gpui_kit::Render for Host {
        fn render(
            &mut self,
            _window: &mut gpui_kit::Window,
            _cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            div().size_full()
        }
    }

    struct PrincipalCounters {
        fail_next: AtomicBool,
        loads: AtomicUsize,
        details: Mutex<PrincipalDetails>,
    }

    impl PrincipalCounters {
        fn new(details: PrincipalDetails) -> Self {
            Self {
                fail_next: AtomicBool::new(false),
                loads: AtomicUsize::new(0),
                details: Mutex::new(details),
            }
        }
    }

    struct TestPrincipalProvider {
        profile: ConnectionProfile,
        counters: Arc<PrincipalCounters>,
    }

    #[async_trait]
    impl ConnectionProvider for TestPrincipalProvider {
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
    impl SqlProvider for TestPrincipalProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["master".to_string()])
        }

        async fn list_tables(
            &self,
            _schema: Option<&str>,
        ) -> CoreResult<Vec<kestrel_core::TableRef>> {
            Ok(Vec::new())
        }

        async fn describe_table(
            &self,
            _table: &kestrel_core::TableRef,
        ) -> CoreResult<Vec<kestrel_core::ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    #[async_trait]
    impl SqlAdminProvider for TestPrincipalProvider {
        fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
            &[
                AdminObjectKind::ServerPrincipals,
                AdminObjectKind::DatabasePrincipals,
            ]
        }

        async fn list_admin_objects(&self, _kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
            Ok(AdminObjectList {
                objects: Vec::new(),
                partial: false,
            })
        }

        async fn principal_details(
            &self,
            _kind: AdminObjectKind,
            _name: &str,
        ) -> CoreResult<PrincipalDetails> {
            self.counters.loads.fetch_add(1, Ordering::SeqCst);
            if self.counters.fail_next.swap(false, Ordering::SeqCst) {
                return Err(CoreError::Query("permission denied".to_string()));
            }
            Ok(self
                .counters
                .details
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone())
        }
    }

    struct TestPrincipalFactory {
        counters: Arc<PrincipalCounters>,
    }

    #[async_trait]
    impl ProviderFactory for TestPrincipalFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Mssql
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(TestPrincipalProvider {
                profile: profile.clone(),
                counters: self.counters.clone(),
            }))
        }
    }

    fn profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "sql",
            ServiceKind::Mssql,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "sa".to_string(),
                secret_key: SecretKey::for_profile(Uuid::nil()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "sa".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile
    }

    fn principal() -> PrincipalInfo {
        PrincipalInfo {
            name: "app_user".to_string(),
            type_code: "S".to_string(),
            type_desc: "SQL_LOGIN".to_string(),
            is_role: false,
            is_fixed: false,
            is_disabled: false,
            default_database: Some("app".to_string()),
            default_schema: Some("dbo".to_string()),
            login_name: Some("app_user".to_string()),
            owner: Some("sa".to_string()),
        }
    }

    fn details() -> PrincipalDetails {
        PrincipalDetails {
            member_of: vec!["db_datareader".to_string(), "db_datawriter".to_string()],
            permissions: vec![
                PrincipalPermission {
                    state: "DENY".to_string(),
                    permission: "SELECT".to_string(),
                    class: "OBJECT".to_string(),
                    securable: Some("dbo.orders".to_string()),
                },
                PrincipalPermission {
                    state: "GRANT".to_string(),
                    permission: "UPDATE".to_string(),
                    class: "OBJECT".to_string(),
                    securable: Some("dbo.orders".to_string()),
                },
            ],
        }
    }

    fn install_services(cx: &mut TestAppContext, counters: Arc<PrincipalCounters>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
            let profiles = Arc::new(ProfileService::new(
                Arc::new(InMemoryProfileStore::new()),
                secrets.clone(),
            ));
            let providers = ProviderRegistry::new();
            providers.register(Arc::new(TestPrincipalFactory { counters }));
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

    fn build_window(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
    ) -> (Entity<ConnectionManager>, &mut VisualTestContext) {
        let captured: Rc<RefCell<Option<Entity<ConnectionManager>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles =
                cx.new(|_| crate::state::ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            *capture.borrow_mut() = Some(connections.clone());
            let host = cx.new(|_| Host);
            Root::new(host, window, cx)
        });
        vcx.simulate_resize(size(px(1000.), px(1000.)));
        let connections = captured
            .borrow_mut()
            .take()
            .expect("window built connections");
        (connections, vcx)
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

    #[test]
    fn permission_state_classification_marks_deny_and_grant() {
        assert_eq!(
            permission_state_kind("DENY"),
            super::PermissionStateKind::Deny
        );
        assert_eq!(
            permission_state_kind(" deny "),
            super::PermissionStateKind::Deny
        );
        assert_eq!(
            permission_state_kind("GRANT"),
            super::PermissionStateKind::Grant
        );
        assert_eq!(
            permission_state_kind("GRANT_WITH_GRANT_OPTION"),
            super::PermissionStateKind::Other
        );
    }

    #[gpui_kit::test]
    fn principal_dialog_renders_attributes_memberships_and_deny_badge(cx: &mut TestAppContext) {
        let counters = Arc::new(PrincipalCounters::new(details()));
        install_services(cx, counters.clone());
        let profile = profile();
        let (connections, vcx) = build_window(cx, profile.clone());

        let (dialog_id, view) = vcx.update(|window, cx| {
            super::open_principal_dialog_inner(
                profile.id,
                None,
                AdminObjectKind::ServerPrincipals,
                principal(),
                connections.clone(),
                window,
                cx,
            )
        });
        let _ = dialog_id;
        wait_until(vcx, |vcx| {
            view.read_with(vcx, |view, _| view.details().is_some())
        });
        render(vcx);

        assert!(
            vcx.debug_bounds("principal-attributes").is_some(),
            "attributes grid renders"
        );
        assert!(
            vcx.debug_bounds("principal-attr-status").is_some(),
            "status attribute renders"
        );
        assert!(
            vcx.debug_bounds("principal-members").is_some(),
            "memberships section renders"
        );
        assert!(
            vcx.debug_bounds("principal-permission-deny-0").is_some(),
            "DENY permission uses the destructive badge selector"
        );
        assert!(
            vcx.debug_bounds("principal-permission-grant-1").is_some(),
            "GRANT permission uses the accent badge selector"
        );
        assert!(
            vcx.debug_bounds("principal-type-badge").is_some(),
            "header shows the principal type badge"
        );

        let loaded = view.read_with(vcx, |view, _| view.details().cloned());
        let loaded = loaded.expect("details loaded");
        assert_eq!(loaded.member_of, details().member_of);
        assert_eq!(loaded.permissions.len(), 2);
        assert_eq!(counters.loads.load(Ordering::SeqCst), 1);
    }

    #[gpui_kit::test]
    fn principal_dialog_shows_error_and_retry_loads_details(cx: &mut TestAppContext) {
        let counters = Arc::new(PrincipalCounters::new(details()));
        counters.fail_next.store(true, Ordering::SeqCst);
        install_services(cx, counters.clone());
        let profile = profile();
        let (connections, vcx) = build_window(cx, profile.clone());

        let (_, view) = vcx.update(|window, cx| {
            super::open_principal_dialog_inner(
                profile.id,
                None,
                AdminObjectKind::ServerPrincipals,
                principal(),
                connections.clone(),
                window,
                cx,
            )
        });
        wait_until(vcx, |vcx| {
            view.read_with(vcx, |view, _| view.error_message().is_some())
        });
        render(vcx);
        assert!(vcx.debug_bounds("principal-error").is_some());
        assert!(view.read_with(vcx, |view, _| {
            view.error_message()
                .is_some_and(|message| message.contains("permission denied"))
        }));

        vcx.update(|window, cx| {
            window.click("principal-retry", cx);
        });
        wait_until(vcx, |vcx| {
            view.read_with(vcx, |view, _| view.details().is_some())
        });
        render(vcx);
        assert!(vcx.debug_bounds("principal-permission-deny-0").is_some());
        assert_eq!(counters.loads.load(Ordering::SeqCst), 2);
    }
}
