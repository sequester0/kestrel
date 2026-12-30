//! Main application shell: title bar, object explorer, dock area and status bar.
//!
//! The workspace owns the shared [`ConnectionManager`] so the explorer and every SQL console see
//! the same sessions: closing a console tab releases its lease, closing the explorer window only
//! hides it, and quitting the app disconnects every live session once.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::path::PathBuf;
use std::pin::pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::dialog::{DialogFooter, DialogId};
use gpui_kit::component::dock::{
    BasePanelView, DockArea, DockEvent, DockLayout, DockPlacement, NodeId, PaneRef, PanelId,
    panel_handle,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::resizable::{ResizableState, h_resizable, resizable_panel, v_resizable};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, StyledExt as _, TitleBar,
    WindowExt as _, h_flex, try_parse_color, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AgentFocus, AuthMethod, CollectionType, ConnectionProfile, CoreResult, DiagramScope,
    Environment, InstallMode, LogTarget, ProviderRegistry, ResourceKind, ResourceRef, ServiceKind,
    ShellContext, SshHostKey, TableRef,
};
use kestrel_terminal::{prepare_external_shell, sweep_stale_sessions};
use uuid::Uuid;

use crate::NewQueryConsole;
use crate::connections::{ConnectionEvent, ConnectionManager};
use crate::consoles::ConsoleRegistry;
use crate::copilot::{CopilotEvent, CopilotPanel};
use crate::dialogs;
use crate::env_style;
use crate::explorer::{ExplorerEvent, ObjectExplorer};
use crate::icons::{Lucide, brand, service_brand_icon};
use crate::islands;
use crate::motion::fade_slide_in;
use crate::panels::sql_panel::{SqlPanel, SqlResultIslandView};
use crate::panels::{
    BucketPanel, BucketPanelEvent, CiCdPanel, CiCdPanelEvent, ConnectionPanel,
    ConnectionPanelEvent, DiagramPanel, DiagramPanelEvent, K8sTerminalEvent, K8sTerminalPanel,
    K8sTerminalState, KvPanel, KvPanelEvent, LogPanel, LogPanelEvent, LogSource, MongoPanel,
    MongoPanelEvent, QueuePanel, QueuePanelEvent, ResourcePanel, ResourcePanelEvent, SqlPanelEvent,
    TerminalServices,
};
use crate::runtime;
use crate::session::{
    LoadOutcome, OpenedTableSource, ResultSplitOrientation, SESSION_VERSION, SavedCopilot,
    SavedSidebar, SavedTab, SavedWindow, SessionStore, SharedSessionStore, WorkspaceSession,
    restore_plan,
};
use crate::shortcuts;
use crate::state::{AppServices, ProfilesEvent, ProfilesModel, StatusMessage};
use crate::status_bar::StatusBarView;
use crate::theme;
use crate::update::{UpdateEvent, UpdateModel};

gpui_kit::actions!(
    kestrel,
    [
        CloseTab,
        NewConnection,
        ReopenClosedTab,
        ToggleTheme,
        ToggleSidebar,
        ToggleCopilot
    ]
);

/// Selects the center tab at a zero-based position. The ninth shortcut selects the last tab.
#[derive(Action, Clone, PartialEq)]
#[action(namespace = kestrel, no_json)]
pub struct SelectTab(pub usize);

/// How many closed tabs can be reopened.
const MAX_CLOSED_TABS: usize = 20;

/// Default width of the object explorer sidebar.
const SIDEBAR_DEFAULT_WIDTH: Pixels = px(272.);

/// Lower bound the explorer can be dragged to.
const SIDEBAR_MIN_WIDTH: Pixels = px(80.);

/// Upper bound the explorer can be dragged to.
const SIDEBAR_MAX_WIDTH: Pixels = px(700.);

/// Default width of the right-side Copilot island.
const COPILOT_DEFAULT_WIDTH: Pixels = px(400.);

/// Lower bound the Copilot island can be dragged to.
const COPILOT_MIN_WIDTH: Pixels = px(280.);

/// Upper bound the Copilot island can be dragged to.
const COPILOT_MAX_WIDTH: Pixels = px(700.);

/// Duration of the explorer sidebar collapse/expand width animation.
const SIDEBAR_TOGGLE_ANIMATION: Duration = Duration::from_millis(200);

/// Duration of the Copilot island open/close width animation.
const COPILOT_TOGGLE_ANIMATION: Duration = Duration::from_millis(200);

/// How long quitting waits for the live sessions to disconnect before the I/O runtime is shut
/// down. A provider that cannot close within this window is abandoned to the runtime shutdown.
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Quiet period after a workspace change before the session snapshot is written in the background.
const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(750);

/// Direction of the in-flight Copilot island width animation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopilotAnim {
    /// Sliding the Copilot island in from zero width to `copilot_width`.
    Opening,
    /// Sliding the Copilot island out from `copilot_width` to zero width.
    Closing,
}

/// Lifecycle of workspace session persistence for this view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionPhase {
    /// No session store is installed, or the saved document is from a newer version or unreadable.
    Disabled,
    /// Profiles and the saved session are still loading; nothing may be written yet.
    Waiting,
    /// Restore finished; layout and panel changes are persisted.
    Active,
}

/// Clamps a persisted or dragged sidebar width to the supported range.
fn clamp_sidebar_width(width: Pixels) -> Pixels {
    let raw = width.as_f32();
    if !raw.is_finite() {
        return SIDEBAR_DEFAULT_WIDTH;
    }
    px(raw.clamp(SIDEBAR_MIN_WIDTH.as_f32(), SIDEBAR_MAX_WIDTH.as_f32()))
}

/// Clamps a persisted or dragged Copilot island width to the supported range.
fn clamp_copilot_width(width: Pixels) -> Pixels {
    let raw = width.as_f32();
    if !raw.is_finite() {
        return COPILOT_DEFAULT_WIDTH;
    }
    px(raw.clamp(COPILOT_MIN_WIDTH.as_f32(), COPILOT_MAX_WIDTH.as_f32()))
}

fn default_theme_export_dir() -> PathBuf {
    let Some(dirs) = directories::UserDirs::new() else {
        return PathBuf::from(".");
    };
    dirs.download_dir()
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs.home_dir().to_path_buf())
}

fn theme_menu_item(entry: theme::ThemeEntry, active: bool) -> PopupMenuItem {
    let id = entry.id;
    let name = entry.name;
    let accessibility_label = name.clone();
    let swatches = entry
        .swatches
        .iter()
        .filter_map(|hex| try_parse_color(hex).ok())
        .collect::<Vec<_>>();
    PopupMenuItem::element(move |_, cx| {
        let theme = cx.theme();
        h_flex().gap_2().items_center().child(
            h_flex()
                .gap_0p5()
                .items_center()
                .children(swatches.iter().copied().map(|color| {
                    div()
                        .size(px(10.))
                        .rounded_full()
                        .border_1()
                        .border_color(theme.border)
                        .bg(color)
                }))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(name.clone()),
                ),
        )
    })
    .accessibility_label(accessibility_label)
    .checked(active)
    .on_click(move |_, window, cx| {
        let _ = theme::apply_theme(&id, Some(window), cx);
    })
}

/// Awaits `work` unless `deadline` completes first.
///
/// The future is dropped when the deadline wins, which only stops the waiting: the disconnects
/// themselves keep running on the I/O runtime until it is shut down.
async fn wait_until(work: impl Future<Output = ()>, deadline: gpui_kit::Task<()>) {
    let mut work = pin!(work);
    let mut deadline = pin!(deadline);
    poll_fn(move |cx| {
        if work.as_mut().poll(cx).is_ready() {
            return Poll::Ready(());
        }
        deadline.as_mut().poll(cx).map(|()| ())
    })
    .await;
}

/// Whether a service kind is served by the SQL console rather than the generic summary panel.
pub fn is_sql_kind(kind: ServiceKind) -> bool {
    matches!(
        kind,
        ServiceKind::Postgres | ServiceKind::Mssql | ServiceKind::MySql
    )
}

/// Which panel flavor serves one service kind when its provider is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelFlavor {
    /// Read-only summary panel.
    Generic,
    /// SQL console.
    Sql,
    /// Key/value browser.
    Kv,
    /// Queue and exchange browser.
    Queue,
    /// Object storage browser.
    Bucket,
    /// CI/CD job browser.
    CiCd,
    /// MongoDB collection browser.
    Document,
}

/// Panel flavor for `kind`, falling back to the generic panel without a provider.
///
/// Keeping this decision in one pure function means an unregistered Redis/RabbitMQ/MinIO/Jenkins
/// provider cannot open a domain panel whose capability calls would immediately fail.
pub(crate) fn panel_flavor_for(kind: ServiceKind, provider_registered: bool) -> PanelFlavor {
    if !provider_registered {
        return PanelFlavor::Generic;
    }
    match kind {
        ServiceKind::Postgres | ServiceKind::Mssql | ServiceKind::MySql => PanelFlavor::Sql,
        ServiceKind::Redis => PanelFlavor::Kv,
        ServiceKind::RabbitMq => PanelFlavor::Queue,
        ServiceKind::Minio => PanelFlavor::Bucket,
        ServiceKind::Jenkins => PanelFlavor::CiCd,
        ServiceKind::MongoDb => PanelFlavor::Document,
        ServiceKind::Kubernetes => PanelFlavor::Generic,
    }
}

/// Panel flavor serving `profile` with the providers registered in the application.
fn panel_flavor(profile: &ConnectionProfile, providers: &ProviderRegistry) -> PanelFlavor {
    panel_flavor_for(profile.kind, providers.supports(profile.kind))
}

/// What explorer inspection of one resource should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceRoute {
    /// Focus the key/value browser on one Redis database index.
    KvDatabase(u32),
    /// Focus the queue browser on one virtual host.
    QueueVHost(String),
    /// Focus the bucket browser on one bucket.
    Bucket(String),
    /// Focus the CI/CD browser on one job, as a full folder path.
    CiCdJob(String),
    /// Open the YAML / Describe resource viewer.
    Resource,
}

/// Routes inspection of `reference` for a connection served by `flavor`.
///
/// Only provider-specific resource labels are routed to a domain panel; anything else (every
/// Kubernetes kind, and labels a future provider introduces) keeps the generic resource viewer.
pub fn route_resource(flavor: PanelFlavor, reference: &ResourceRef) -> ResourceRoute {
    let ResourceKind::Other(label) = &reference.kind else {
        return ResourceRoute::Resource;
    };
    match (flavor, label.as_str()) {
        (PanelFlavor::Kv, "Database") => {
            // The Redis explorer lists logical databases as `db0`, `db1`, ... .
            let name = reference.name.trim();
            let index = name
                .strip_prefix("db")
                .unwrap_or(name)
                .parse::<u32>()
                .unwrap_or(0);
            ResourceRoute::KvDatabase(index)
        }
        (PanelFlavor::Queue, "VHost") => {
            let vhost = reference.name.trim();
            ResourceRoute::QueueVHost(if vhost.is_empty() {
                "/".to_string()
            } else {
                vhost.to_string()
            })
        }
        (PanelFlavor::Bucket, "Bucket") => ResourceRoute::Bucket(reference.name.clone()),
        (PanelFlavor::CiCd, "Job") => {
            let job = match &reference.namespace {
                Some(namespace) if !namespace.trim().is_empty() => {
                    format!("{}/{}", namespace.trim(), reference.name.trim())
                }
                _ => reference.name.clone(),
            };
            ResourceRoute::CiCdJob(job)
        }
        _ => ResourceRoute::Resource,
    }
}

/// Whether two snapshots of the same profile describe a different live session.
///
/// Presentation fields (name, environment, tags) never force a reconnect; only the values the
/// provider was configured with do.
fn connection_parameters_changed(left: &ConnectionProfile, right: &ConnectionProfile) -> bool {
    left.kind != right.kind
        || left.host != right.host
        || left.port != right.port
        || left.database != right.database
        || left.auth_source != right.auth_source
        || left.auth != right.auth
        || left.tls != right.tls
        || left.read_only != right.read_only
        || left.ssh != right.ssh
}

/// Stable map key of one log target.
fn log_key(connection_id: Uuid, target: &LogTarget) -> String {
    format!(
        "{connection_id}|{}|{}|{}|{}",
        target
            .kind
            .as_ref()
            .map(ResourceKind::label)
            .unwrap_or_default(),
        target.namespace.as_deref().unwrap_or_default(),
        target.name,
        target.container.as_deref().unwrap_or_default()
    )
}

/// Stable map key of one MongoDB collection tab: connection, database and collection.
fn mongo_key(connection_id: Uuid, database: Option<&str>, collection: Option<&str>) -> String {
    format!(
        "{connection_id}|{}|{}",
        database.unwrap_or_default(),
        collection.unwrap_or_default()
    )
}

/// Maps a MongoDB collection kind from the explorer onto its core enum.
fn collection_type_from_kind(kind: &str) -> CollectionType {
    match kind.trim().to_ascii_lowercase().as_str() {
        "collection" => CollectionType::Collection,
        "view" => CollectionType::View,
        "timeseries" | "time_series" => CollectionType::TimeSeries,
        other => CollectionType::Other(other.to_string()),
    }
}

/// Stable map key of one ER diagram tab: connection, database and scope.
fn diagram_key(connection_id: Uuid, database: Option<&str>, scope: &DiagramScope) -> String {
    let database = database.unwrap_or_default();
    let scope_key = match scope {
        DiagramScope::Database => "database".to_string(),
        DiagramScope::Schema(schema) => format!("schema:{schema}"),
        DiagramScope::Table(table) => format!("table:{}::{}", table.schema, table.name),
        DiagramScope::Tables(ids) => {
            let mut ids = ids.clone();
            ids.sort();
            ids.dedup();
            let mut key = String::from("tables:");
            for table in &ids {
                key.push_str(&table.schema.len().to_string());
                key.push(':');
                key.push_str(&table.schema);
                key.push_str(&table.name.len().to_string());
                key.push(':');
                key.push_str(&table.name);
            }
            key
        }
    };
    format!("{connection_id}|{}:{database}|{scope_key}", database.len())
}

/// Stable map key of one inspected resource.
fn resource_key(connection_id: Uuid, reference: &ResourceRef) -> String {
    format!(
        "{connection_id}|{}|{}|{}",
        reference.kind.label(),
        reference.namespace.as_deref().unwrap_or_default(),
        reference.name
    )
}

/// Tab group currently holding `panel_id`, wherever the dock places it.
fn panel_group(area: &DockArea, panel_id: PanelId) -> Option<NodeId> {
    [
        DockPlacement::Center,
        DockPlacement::Left,
        DockPlacement::Right,
        DockPlacement::Bottom,
    ]
    .into_iter()
    .filter_map(|placement| area.layout(placement))
    .find_map(|tree| tree.find_panel_node(panel_id))
}

/// Active panel of a center tab group, or `None` once the group is gone.
fn active_panel_in_group(area: &DockArea, group: NodeId) -> Option<PanelId> {
    let mut found = None;
    area.layout(DockPlacement::Center)?
        .root()
        .walk(&mut |node| {
            if node.id() == group
                && let PaneRef::Tabs { panels, active_ix } = node.kind()
            {
                found = panels.get(active_ix).copied();
            }
        });
    found
}

/// First tab group in the center region, which is where a new panel would merge.
fn center_merge_group(area: &DockArea) -> Option<NodeId> {
    let tree = area.layout(DockPlacement::Center)?;
    let mut found = None;
    tree.root().walk(&mut |node| {
        if found.is_none() && matches!(node.kind(), PaneRef::Tabs { .. }) {
            found = Some(node.id());
        }
    });
    found
}

/// One open non-SQL connection tab, in whichever panel flavour its service kind needs.
enum OpenPanel {
    /// Read-only summary panel for non-SQL services without a domain panel.
    Generic(Entity<ConnectionPanel>),
    /// Key/value browser for Redis.
    Kv(Entity<KvPanel>),
    /// Queue and exchange browser for RabbitMQ.
    Queue(Entity<QueuePanel>),
    /// Object storage browser for MinIO.
    Bucket(Entity<BucketPanel>),
    /// CI/CD job browser for Jenkins.
    CiCd(Entity<CiCdPanel>),
    /// Live log stream of one pod, deployment or build target.
    Log(Entity<LogPanel>),
    /// YAML / Describe viewer of one cluster resource.
    Resource(Entity<ResourcePanel>),
    /// Interactive ER diagram tab.
    Diagram(Entity<DiagramPanel>),
    /// MongoDB collection browser tab.
    Mongo(Entity<MongoPanel>),
    /// Embedded Kubernetes terminal tab.
    Terminal(Entity<K8sTerminalPanel>),
}

impl OpenPanel {
    fn entity_id(&self) -> EntityId {
        match self {
            Self::Generic(panel) => panel.entity_id(),
            Self::Kv(panel) => panel.entity_id(),
            Self::Queue(panel) => panel.entity_id(),
            Self::Bucket(panel) => panel.entity_id(),
            Self::CiCd(panel) => panel.entity_id(),
            Self::Log(panel) => panel.entity_id(),
            Self::Resource(panel) => panel.entity_id(),
            Self::Diagram(panel) => panel.entity_id(),
            Self::Mongo(panel) => panel.entity_id(),
            Self::Terminal(panel) => panel.entity_id(),
        }
    }

    fn panel_view(&self) -> Arc<dyn BasePanelView> {
        match self {
            Self::Generic(panel) => panel_handle(panel.clone()),
            Self::Kv(panel) => panel_handle(panel.clone()),
            Self::Queue(panel) => panel_handle(panel.clone()),
            Self::Bucket(panel) => panel_handle(panel.clone()),
            Self::CiCd(panel) => panel_handle(panel.clone()),
            Self::Log(panel) => panel_handle(panel.clone()),
            Self::Resource(panel) => panel_handle(panel.clone()),
            Self::Diagram(panel) => panel_handle(panel.clone()),
            Self::Mongo(panel) => panel_handle(panel.clone()),
            Self::Terminal(panel) => panel_handle(panel.clone()),
        }
    }

    /// Flavor of a connection tab; log, resource and diagram viewers are not connection tabs.
    fn flavor(&self) -> Option<PanelFlavor> {
        match self {
            Self::Generic(_) => Some(PanelFlavor::Generic),
            Self::Kv(_) => Some(PanelFlavor::Kv),
            Self::Queue(_) => Some(PanelFlavor::Queue),
            Self::Bucket(_) => Some(PanelFlavor::Bucket),
            Self::CiCd(_) => Some(PanelFlavor::CiCd),
            Self::Mongo(_) => Some(PanelFlavor::Document),
            Self::Log(_) | Self::Resource(_) | Self::Diagram(_) | Self::Terminal(_) => None,
        }
    }
}

/// An open panel together with the subscription that drops it from the map when it closes.
///
/// Keeping the subscription next to the panel means closing a tab also unsubscribes from it,
/// instead of leaking one subscription per panel for the lifetime of the workspace.
struct OpenTab {
    panel: OpenPanel,
    _subscription: Option<Subscription>,
}

impl OpenTab {
    fn panel_id(&self) -> PanelId {
        PanelId::from(self.panel.entity_id())
    }
}

/// One open SQL console together with the subscription that forgets it when it closes.
struct ConsoleTab {
    panel: Entity<SqlPanel>,
    panel_id: PanelId,
    result_view: Entity<SqlResultIslandView>,
    _subscription: Subscription,
}

/// A connection and optional query that the visual verification mode should open on startup.
#[derive(Debug, Clone)]
struct DemoRequest {
    connection_name: String,
    sql: Option<String>,
    mongo_collection: Option<(String, String)>,
}

/// A demo log panel that still has to wait for its connection.
#[derive(Debug, Clone)]
struct DemoLogRequest {
    connection_name: String,
    namespace: String,
    pod_name: String,
    focus: bool,
}

/// A demo Kubernetes terminal tab that waits for its connection profile to load.
#[derive(Debug, Clone)]
struct DemoTerminalRequest {
    connection_name: String,
    namespace: Option<String>,
}

/// What a confirmed production-gated terminal action should do.
#[derive(Clone)]
enum TerminalAction {
    /// Open a new embedded terminal tab.
    Embedded,
    /// Launch a detached external terminal window.
    External,
    /// Restart the shell inside an existing terminal panel after the gate passes.
    Restart(Entity<K8sTerminalPanel>),
}

/// Formats a routine-definition fetch failure as SQL comments so it can sit in a console.
fn routine_definition_error_comment(error: &str) -> String {
    let mut comment = String::from("-- Failed to load routine definition:");
    for line in error.lines() {
        comment.push_str("\n-- ");
        comment.push_str(line);
    }
    comment
}

/// The root view of the main window.
pub struct WorkspaceView {
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    explorer: Entity<ObjectExplorer>,
    status_bar: Entity<StatusBarView>,
    update_model: Entity<UpdateModel>,
    dock_area: Entity<DockArea>,
    /// Open SQL consoles with per-connection ordinals and MRU ordering.
    consoles: ConsoleRegistry<ConsoleTab>,
    connection_panels: HashMap<Uuid, OpenTab>,
    /// MongoDB collection tabs keyed by connection, database and collection.
    mongo_panels: HashMap<String, OpenTab>,
    /// Log tabs keyed by connection, target and container.
    log_panels: HashMap<String, OpenTab>,
    /// Resource viewer tabs keyed by connection and resource reference.
    resource_panels: HashMap<String, OpenTab>,
    /// ER diagram tabs keyed by connection, database and diagram scope.
    diagram_panels: HashMap<String, OpenTab>,
    /// Embedded Kubernetes terminal tabs, keyed by the terminal panel entity id.
    terminal_panels: HashMap<EntityId, OpenTab>,
    /// Monotonic restart generation per terminal panel, used to discard stale async restarts.
    terminal_restart_generations: HashMap<EntityId, u64>,
    /// Last profile snapshot the panel sync saw, used to detect deletions and edits.
    known_profiles: HashMap<Uuid, ConnectionProfile>,
    /// Deduplicated SSH host key prompts waiting for user confirmation.
    host_key_prompts: dialogs::HostKeyPromptQueue,
    /// Dialog id of the open SSH host key confirmation modal, if any.
    host_key_dialog_id: Option<DialogId>,
    /// Entity of the open SSH host key confirmation modal, if any.
    host_key_dialog_view: Option<Entity<dialogs::SshHostKeyDialogView>>,
    sidebar_collapsed: bool,
    sidebar_width: Pixels,
    sidebar_state: Entity<ResizableState>,
    /// Incremented on every user-triggered sidebar toggle to key one-shot width animations.
    sidebar_anim_seq: u64,
    /// True while the explorer is animating from the collapsed state back to `sidebar_width`.
    sidebar_animating_expand: bool,
    /// True while the explorer is animating from `sidebar_width` down to zero width.
    sidebar_animating_collapse: bool,
    copilot: Entity<CopilotPanel>,
    copilot_open: bool,
    copilot_width: Pixels,
    copilot_state: Entity<ResizableState>,
    /// Incremented on every Copilot toggle to key one-shot width animations and invalidate stale
    /// animation completion timers.
    copilot_anim_seq: u64,
    /// Direction of the active 200ms Copilot open/close animation, if any.
    copilot_animating: Option<CopilotAnim>,
    /// Where the SQL console result pane is docked relative to the editor.
    sql_result_orientation: ResultSplitOrientation,
    session_store: Option<Arc<SessionStore>>,
    session_phase: SessionPhase,
    loaded_session: Option<LoadOutcome>,
    window_bounds: Option<SavedWindow>,
    session_save_seq: Arc<AtomicU64>,
    last_saved_session: Arc<Mutex<Option<(u64, WorkspaceSession)>>>,
    /// Closed tabs that can be reopened, most recent last. Kept in memory only.
    closed_tabs: Vec<SavedTab>,
    session_save_task: Option<Task<()>>,
    demo_request: Option<DemoRequest>,
    demo_log_request: Option<DemoLogRequest>,
    demo_terminal_request: Option<DemoTerminalRequest>,
    /// Connection the demo SQL console was opened on, so a later log tab can hand focus back.
    demo_sql_connection: Option<Uuid>,
    /// Periodic 60s stale session directory sweep while external terminals were launched.
    external_sweep_task: Option<Task<()>>,
    /// Center panel that was clicked, opened or selected last, with the tab group it was in.
    last_center_panel: Option<(PanelId, NodeId)>,
    /// Mouse press shared with the tab groups.
    dock_press: crate::dock_skin::PressState,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl WorkspaceView {
    /// Builds the shell and its global services.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles = cx.new(|_| ProfilesModel::default());
        let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
        profiles.update(cx, |model, cx| model.reload(cx));

        let session_store = cx
            .try_global::<SharedSessionStore>()
            .map(|shared| shared.0.clone());
        let session_phase = if session_store.is_some() {
            SessionPhase::Waiting
        } else {
            SessionPhase::Disabled
        };
        let session_save_seq = Arc::new(AtomicU64::new(0));
        let last_saved_session: Arc<Mutex<Option<(u64, WorkspaceSession)>>> =
            Arc::new(Mutex::new(None));
        let window_bounds = Some(SavedWindow::from_window_bounds(window.window_bounds()));

        let explorer =
            cx.new(|cx| ObjectExplorer::new(profiles.clone(), connections.clone(), window, cx));
        let update_model = cx.new(UpdateModel::new);
        let status_bar =
            cx.new(|cx| StatusBarView::new(profiles.clone(), update_model.clone(), cx));
        let sidebar_state = cx.new(|_| ResizableState::default());
        let copilot =
            cx.new(|cx| CopilotPanel::new(profiles.clone(), connections.clone(), window, cx));
        let copilot_state = cx.new(|_| ResizableState::default());

        // The welcome view lives outside the dock: the center shows it while the dock is empty,
        // and the first real tab replaces it without making "Welcome" a closable tab.
        let workspace = cx.weak_entity();
        let on_close: crate::dock_skin::CloseTab = Rc::new(
            move |panel_id: PanelId, window: &mut Window, cx: &mut App| {
                let _ = workspace.update(cx, |this, cx| this.close_tab(panel_id, window, cx));
            },
        );
        let workspace = cx.weak_entity();
        let on_click: crate::dock_skin::ClickPanel =
            Rc::new(move |panel_id, dragged_from, _, cx| {
                let workspace = workspace.clone();
                // The click may select or move a tab, which the dock applies one effect later. Reading
                // the group before that would pass through the old tab and reset Copilot.
                cx.defer(move |cx| {
                    cx.defer(move |cx| {
                        let _ = workspace.update(cx, |this, cx| {
                            let group = panel_group(this.dock_area.read(cx), panel_id);
                            if dragged_from.is_none() || group != dragged_from {
                                this.on_center_panel_used(panel_id, cx);
                            }
                        });
                    });
                });
            });
        let dock_press = crate::dock_skin::PressState::default();
        let dock_area = crate::dock_skin::dock_area(
            "kestrel-main-dock",
            Some(1),
            on_close,
            on_click,
            dock_press.clone(),
            window,
            cx,
        );

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(
            &dock_area,
            window,
            |this, _, event: &DockEvent, window, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    this.on_dock_layout_changed(window, cx);
                    this.mark_session_dirty(cx);
                }
            },
        ));

        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            let next = SavedWindow::from_window_bounds(window.window_bounds());
            if this.window_bounds != Some(next) {
                this.window_bounds = Some(next);
                this.mark_session_dirty(cx);
            }
        }));

        // Use `subscribe_in`: the callback runs while this view is already borrowed, so it must
        // receive the window directly instead of re-entering through an entity update.
        subscriptions.push(cx.subscribe_in(
            &explorer,
            window,
            |this, _, event: &ExplorerEvent, window, cx| {
                this.on_explorer_event(event.clone(), window, cx);
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &copilot,
            window,
            |this, _, event: &CopilotEvent, window, cx| {
                this.on_copilot_event(event.clone(), window, cx);
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &update_model,
            window,
            |this, _, event: &UpdateEvent, window, cx| {
                if matches!(event, UpdateEvent::RestartRequested) {
                    this.request_update_restart(window, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &profiles,
            window,
            |this, _, event: &ProfilesEvent, window, cx| {
                if matches!(event, ProfilesEvent::Changed) {
                    this.sync_connection_panels(window, cx);
                    this.try_restore_session(window, cx);
                    this.try_open_demo(window, cx);
                }
            },
        ));

        // A demo log panel can only be created once its connection is ready; the request waits
        // for the matching `StateChanged` event instead of polling.
        subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, window, cx| match event {
                ConnectionEvent::StateChanged(_) | ConnectionEvent::CatalogChanged(..) => {
                    if matches!(event, ConnectionEvent::StateChanged(_)) {
                        this.try_open_demo(window, cx);
                    }
                }
                ConnectionEvent::HostKeyUnknown {
                    profile_id,
                    database,
                    host_key,
                } => {
                    this.handle_host_key_unknown(
                        *profile_id,
                        database.clone(),
                        host_key.clone(),
                        window,
                        cx,
                    );
                }
            },
        ));

        // Closing the app must not leave provider sockets open. The manager owns every session,
        // so one call starts all the disconnects; quitting then waits for them (bounded by a short
        // timeout) so the Terminate frames leave before the I/O runtime is shut down.
        subscriptions.push(cx.on_app_quit(|this, cx| {
            this.flush_session(cx);
            this.shutdown_terminals(cx);
            let disconnects = this
                .connections
                .update(cx, |manager, cx| manager.disconnect_all(cx));
            let deadline = cx.background_executor().timer(DISCONNECT_TIMEOUT);
            async move {
                wait_until(
                    async move {
                        for disconnect in disconnects {
                            let _ = disconnect.await;
                        }
                    },
                    deadline,
                )
                .await;
            }
        }));

        subscriptions.push(cx.on_release(|this, cx| this.flush_session(cx)));

        if let Some(store) = session_store.clone() {
            let task = runtime::spawn_blocking_io(cx, move || -> CoreResult<LoadOutcome> {
                Ok(store.load())
            });
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.session_phase != SessionPhase::Waiting {
                        return;
                    }
                    let outcome = match result {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "could not load the saved workspace session"
                            );
                            LoadOutcome::Unreadable
                        }
                    };
                    this.loaded_session = Some(outcome);
                    this.try_restore_session(window, cx);
                });
            })
            .detach();
        }

        let known_profiles = profiles
            .read(cx)
            .profiles
            .iter()
            .map(|profile| (profile.id, profile.clone()))
            .collect();
        let host_key_prompts = dialogs::HostKeyPromptQueue::default();
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        Self {
            profiles,
            connections,
            explorer,
            status_bar,
            update_model,
            dock_area,
            consoles: ConsoleRegistry::new(),
            connection_panels: HashMap::new(),
            mongo_panels: HashMap::new(),
            log_panels: HashMap::new(),
            resource_panels: HashMap::new(),
            diagram_panels: HashMap::new(),
            terminal_panels: HashMap::new(),
            terminal_restart_generations: HashMap::new(),
            known_profiles,
            host_key_prompts,
            host_key_dialog_id: None,
            host_key_dialog_view: None,
            sidebar_collapsed: false,
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            sidebar_state,
            sidebar_anim_seq: 0,
            sidebar_animating_expand: false,
            sidebar_animating_collapse: false,
            copilot,
            copilot_open: false,
            copilot_width: COPILOT_DEFAULT_WIDTH,
            copilot_state,
            copilot_anim_seq: 0,
            copilot_animating: None,
            sql_result_orientation: ResultSplitOrientation::default(),
            session_store,
            session_phase,
            loaded_session: None,
            window_bounds,
            session_save_seq,
            last_saved_session,
            closed_tabs: Vec::new(),
            session_save_task: None,
            demo_request: None,
            demo_log_request: None,
            demo_terminal_request: None,
            demo_sql_connection: None,
            external_sweep_task: None,
            last_center_panel: None,
            dock_press,
            focus_handle,
            _subscriptions: subscriptions,
        }
    }

    /// Queues an unknown SSH host key from a connection attempt and opens the modal when needed.
    fn handle_host_key_unknown(
        &mut self,
        profile_id: Uuid,
        database: Option<String>,
        host_key: SshHostKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .host_key_prompts
            .enqueue(profile_id, database, host_key)
        {
            self.open_host_key_prompt(window, cx);
        }
    }

    /// Opens the host key confirmation modal for the active queued prompt.
    fn open_host_key_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.host_key_dialog_id.is_some() {
            return;
        }
        let Some(host_key) = self
            .host_key_prompts
            .active()
            .map(|prompt| prompt.host_key.clone())
        else {
            return;
        };
        let trust_workspace = cx.entity().downgrade();
        let cancel_workspace = cx.entity().downgrade();
        let close_workspace = cx.entity().downgrade();
        let on_trust = move |window: &mut Window, cx: &mut App| {
            let _ = trust_workspace.update(cx, |this, cx| this.trust_active_host_key(window, cx));
        };
        let on_cancel = move |window: &mut Window, cx: &mut App| {
            let _ = cancel_workspace.update(cx, |this, cx| this.cancel_active_host_key(window, cx));
        };
        let on_close = move |window: &mut Window, cx: &mut App| {
            let _ = close_workspace.update(cx, |this, cx| {
                this.handle_host_key_dialog_dismissed(window, cx)
            });
        };
        let (dialog_id, view) =
            dialogs::open_ssh_host_key_dialog(host_key, on_trust, on_cancel, on_close, window, cx);
        self.host_key_dialog_id = Some(dialog_id);
        self.host_key_dialog_view = Some(view);
    }

    /// Clears the modal state and discards the active prompt after a framework dismissal
    /// (Escape, backdrop press or the title-bar close button).
    fn handle_host_key_dialog_dismissed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The dialog framework already closed the modal; clear our handles before promoting so a
        // queued prompt opens a fresh modal instead of updating the closed view.
        self.host_key_dialog_id = None;
        self.host_key_dialog_view = None;
        if self.host_key_prompts.take_active().is_none() {
            return;
        }
        self.advance_host_key_prompt(window, cx);
    }

    /// Trusts the exact host key shown in the active prompt and retries every queued attempt.
    fn trust_active_host_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.host_key_prompts.active().cloned() else {
            return;
        };
        match AppServices::global(cx)
            .ssh_host_keys
            .trust(&prompt.host_key)
        {
            Ok(()) => {
                let Some(active) = self.host_key_prompts.take_active() else {
                    return;
                };
                let host = active.host_key.host.clone();
                let port = active.host_key.port;
                let mut retries = active.retries;
                // A trusted key applies to the whole `host:port`, so any queued prompt for a
                // different fingerprint of that endpoint must be retried against the host-key
                // store rather than offered for trust. The store will refuse a changed key.
                for evicted in self.host_key_prompts.take_queued_for_endpoint(&host, port) {
                    for retry in evicted.retries {
                        if !retries.contains(&retry) {
                            retries.push(retry);
                        }
                    }
                }
                let profiles = self.profiles.clone();
                for retry in retries {
                    if profiles.read(cx).profile(retry.profile_id).is_none() {
                        continue;
                    }
                    match retry.database {
                        Some(database) => {
                            self.connections.update(cx, |manager, cx| {
                                manager.ensure_database_connected(retry.profile_id, database, cx);
                            });
                        }
                        None => {
                            self.connections.update(cx, |manager, cx| {
                                manager.ensure_connected(retry.profile_id, cx);
                            });
                        }
                    }
                }
                self.advance_host_key_prompt(window, cx);
            }
            Err(err) => {
                let message = format!("Could not trust SSH host key: {err}");
                if let Some(view) = self.host_key_dialog_view.clone() {
                    view.update(cx, |view, cx| view.set_error(Some(message), cx));
                } else {
                    self.profiles.update(cx, |model, cx| {
                        model.set_status(StatusMessage::error(message), cx)
                    });
                }
            }
        }
    }

    /// Dismisses the active host key prompt without trusting the key or retrying its profiles.
    fn cancel_active_host_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.host_key_prompts.take_active().is_none() {
            return;
        }
        self.advance_host_key_prompt(window, cx);
    }

    /// Closes the current modal and opens a fresh one for the next queued prompt, if any.
    ///
    /// `close_dialog_by_id` does not invoke the dialog's `on_close` callback, so this path owns
    /// clearing the handles itself.
    fn advance_host_key_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(dialog_id) = self.host_key_dialog_id.take() {
            window.close_dialog_by_id(dialog_id, cx);
        }
        self.host_key_dialog_view = None;
        if self.host_key_prompts.promote_next().is_some() {
            self.open_host_key_prompt(window, cx);
        }
    }

    /// Whether the explorer is currently collapsed.
    pub fn sidebar_collapsed(&self) -> bool {
        self.sidebar_collapsed
    }

    /// Whether the Copilot island is open.
    pub fn copilot_open(&self) -> bool {
        self.copilot_open
    }

    /// The Copilot panel entity owned by the workspace.
    pub fn copilot(&self) -> Entity<CopilotPanel> {
        self.copilot.clone()
    }

    /// Collects every center tab in visual order and the active panel of the focused, zoomed, last
    /// used or first populated tab group, in that order of preference.
    fn center_tabs(&self, window: Option<&Window>, cx: &App) -> (Vec<PanelId>, Option<PanelId>) {
        let area = self.dock_area.read(cx);
        let Some(tree) = area.layout(DockPlacement::Center) else {
            return (Vec::new(), None);
        };
        let zoomed = area.zoomed_group();
        let mut panels_in_order = Vec::new();
        let mut focused_active = None;
        let mut zoomed_active = None;
        let mut last_active = None;
        let mut first_active = None;
        tree.root().walk(&mut |node| {
            let PaneRef::Tabs { panels, active_ix } = node.kind() else {
                return;
            };
            panels_in_order.extend_from_slice(panels);
            let active = panels.get(active_ix).copied();
            if first_active.is_none() && !panels.is_empty() {
                first_active = active;
            }
            if zoomed == Some(node.id()) {
                zoomed_active = active;
            }
            if let Some((panel_id, group)) = self.last_center_panel
                && (panels.contains(&panel_id) || (last_active.is_none() && group == node.id()))
            {
                // The group stands in for a panel that was closed.
                last_active = active;
            }
            if focused_active.is_none()
                && let Some(window) = window
                && panels.iter().any(|panel_id| {
                    area.panel(*panel_id)
                        .is_some_and(|view| view.focus_handle(cx).contains_focused(window, cx))
                })
            {
                focused_active = active;
            }
        });
        (
            panels_in_order,
            focused_active
                .or(zoomed_active)
                .or(last_active)
                .or(first_active),
        )
    }

    /// Describes an open tab so it can be opened again, or `None` for tabs that are not saved.
    fn saved_tab(&self, panel_id: PanelId, cx: &App) -> Option<SavedTab> {
        if let Some(entry) = self
            .consoles
            .iter()
            .find(|entry| entry.value.panel_id == panel_id)
        {
            Some(entry.value.panel.read(cx).saved_tab(cx))
        } else if let Some(tab) = self
            .connection_panels
            .values()
            .find(|tab| tab.panel_id() == panel_id)
        {
            match &tab.panel {
                OpenPanel::Generic(panel) => Some(panel.read(cx).saved_tab(cx)),
                OpenPanel::Kv(panel) => Some(panel.read(cx).saved_tab(cx)),
                OpenPanel::Queue(panel) => Some(panel.read(cx).saved_tab(cx)),
                OpenPanel::Bucket(panel) => Some(panel.read(cx).saved_tab(cx)),
                OpenPanel::CiCd(panel) => Some(panel.read(cx).saved_tab(cx)),
                OpenPanel::Mongo(panel) => Some(panel.read(cx).saved_tab(cx)),
                OpenPanel::Log(_) | OpenPanel::Resource(_) | OpenPanel::Diagram(_) => None,
                OpenPanel::Terminal(_) => None,
            }
        } else if let Some(tab) = self
            .mongo_panels
            .values()
            .find(|tab| tab.panel_id() == panel_id)
        {
            match &tab.panel {
                OpenPanel::Mongo(panel) => Some(panel.read(cx).saved_tab(cx)),
                _ => None,
            }
        } else {
            // Log, resource and diagram viewers are not persisted in v1.
            None
        }
    }

    /// Remembers the center panel in use, which the dock does not report between tab groups.
    fn on_center_panel_used(&mut self, panel_id: PanelId, cx: &mut Context<Self>) {
        // A click on a close button arrives after its panel is gone.
        let Some(group) = panel_group(self.dock_area.read(cx), panel_id) else {
            return;
        };
        let previous = self.center_tabs(None, cx).1;
        self.last_center_panel = Some((panel_id, group));
        if self.center_tabs(None, cx).1 != previous {
            self.sync_copilot_context(cx);
            self.mark_session_dirty(cx);
            cx.notify();
        }
    }

    /// Persisted description of the current center tabs and sidebar layout.
    fn snapshot_session(&self, cx: &App) -> WorkspaceSession {
        let (panel_ids, active_panel_id) = self.center_tabs(None, cx);
        let mut tabs = Vec::new();
        let mut active_tab = None;

        for panel_id in panel_ids {
            if let Some(saved) = self.saved_tab(panel_id, cx) {
                if Some(panel_id) == active_panel_id {
                    active_tab = Some(tabs.len());
                }
                tabs.push(saved);
            }
        }

        WorkspaceSession {
            version: SESSION_VERSION,
            tabs,
            active_tab,
            sidebar: SavedSidebar {
                collapsed: self.sidebar_collapsed,
                width: Some(f32::from(self.sidebar_width)),
            },
            copilot: SavedCopilot {
                open: self.copilot_open,
                width: f32::from(self.copilot_width),
            },
            sql_result_orientation: self.sql_result_orientation,
            window: self.window_bounds,
        }
    }

    fn last_saved_is(&self, snapshot: &WorkspaceSession) -> bool {
        self.last_saved_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|(_, last)| last == snapshot)
    }

    fn record_saved_session(
        last_saved: &Mutex<Option<(u64, WorkspaceSession)>>,
        seq: u64,
        snapshot: WorkspaceSession,
    ) {
        let mut saved = last_saved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if saved
            .as_ref()
            .is_none_or(|(saved_seq, _)| seq >= *saved_seq)
        {
            *saved = Some((seq, snapshot));
        }
    }

    fn apply_sidebar_width(&mut self, width: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let width = clamp_sidebar_width(width);
        self.sidebar_width = width;
        if !self.sidebar_state.read(cx).sizes().is_empty() {
            self.sidebar_state.update(cx, |state, cx| {
                state.resize_panel(0, width, window, cx);
            });
        }
    }

    fn apply_copilot_width(&mut self, width: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let width = clamp_copilot_width(width);
        self.copilot_width = width;
        if !self.copilot_state.read(cx).sizes().is_empty() {
            self.copilot_state.update(cx, |state, cx| {
                state.resize_panel(1, width, window, cx);
            });
        }
    }

    /// Restores the saved workspace once both the profile list and the session file have loaded.
    fn try_restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session_phase != SessionPhase::Waiting
            || self.loaded_session.is_none()
            || !self.profiles.read(cx).loaded
        {
            return;
        }
        let Some(outcome) = self.loaded_session.clone() else {
            return;
        };

        let session = match outcome {
            LoadOutcome::Unsupported | LoadOutcome::Unreadable => {
                self.session_phase = SessionPhase::Disabled;
                return;
            }
            LoadOutcome::Missing | LoadOutcome::Corrupt => {
                self.session_phase = SessionPhase::Active;
                return;
            }
            LoadOutcome::Loaded(session) => session,
        };

        self.sidebar_collapsed = session.sidebar.collapsed;
        if let Some(width) = session.sidebar.width {
            self.apply_sidebar_width(px(width), window, cx);
        }
        self.copilot_open = session.copilot.open;
        self.apply_copilot_width(px(session.copilot.width), window, cx);
        self.sql_result_orientation = session.sql_result_orientation;
        let existing_panels: Vec<_> = self
            .consoles
            .iter()
            .map(|entry| entry.value.panel.clone())
            .collect();
        for panel in existing_panels {
            panel.update(cx, |panel, cx| {
                panel.set_result_orientation(self.sql_result_orientation, cx);
            });
        }

        let profiles = self.profiles.read(cx).profiles.clone();
        let providers = AppServices::global(cx).providers.clone();
        let (planned_tabs, planned_active) = restore_plan(&session, &profiles, providers.as_ref());

        let (user_panel_ids, user_active_panel_id) = self.center_tabs(Some(window), cx);
        let user_views: Vec<(PanelId, Arc<dyn BasePanelView>)> = user_panel_ids
            .iter()
            .filter_map(|panel_id| {
                self.dock_area
                    .read(cx)
                    .panel(*panel_id)
                    .cloned()
                    .map(|view| (*panel_id, view))
            })
            .collect();
        let user_active_index = user_active_panel_id.and_then(|active| {
            user_views
                .iter()
                .position(|(panel_id, _)| *panel_id == active)
        });

        let mut restored_views: Vec<(PanelId, Arc<dyn BasePanelView>)> = Vec::new();
        let mut saved_to_layout = vec![None; planned_tabs.len()];
        for (ix, tab) in planned_tabs.into_iter().enumerate() {
            let connection_id = tab.connection_id();
            let Some(profile) = profiles
                .iter()
                .find(|profile| profile.id == connection_id)
                .cloned()
            else {
                continue;
            };

            if self.owns_connection_tab(&tab) {
                // A user tab opened before restore finished already owns this key.
                continue;
            }

            let restored = self.build_saved_tab(profile, tab, window, cx);
            saved_to_layout[ix] = Some(restored_views.len());
            restored_views.push(restored);
        }

        let restored_active = planned_active.and_then(|active| {
            saved_to_layout
                .get(active)
                .copied()
                .flatten()
                .or_else(|| {
                    (0..active)
                        .rev()
                        .find_map(|left| saved_to_layout.get(left).copied().flatten())
                })
                .or_else(|| saved_to_layout.iter().copied().flatten().next())
        });

        let restored_count = restored_views.len();
        let user_count = user_views.len();
        let total = restored_count + user_count;
        let active_ix = if user_count > 0 {
            restored_count + user_active_index.unwrap_or(0)
        } else {
            restored_active.unwrap_or(0)
        };
        let active_ix = active_ix.min(total.saturating_sub(1));
        let active_panel_id = if user_count > 0 {
            user_active_index
                .and_then(|ix| user_views.get(ix).map(|(panel_id, _)| *panel_id))
                .or_else(|| user_views.first().map(|(panel_id, _)| *panel_id))
        } else {
            restored_views.get(active_ix).map(|(panel_id, _)| *panel_id)
        };

        if total > 0 {
            let mut layout = DockLayout::tabs();
            for (_, view) in restored_views.into_iter().chain(user_views) {
                layout = layout.panel_view(view, cx);
            }
            let layout = layout.active_index(active_ix);
            self.dock_area
                .update(cx, |area, cx| area.set_center(layout, window, cx));

            if let Some(panel_id) = active_panel_id {
                let key = self
                    .consoles
                    .iter()
                    .find(|entry| entry.value.panel_id == panel_id)
                    .map(|entry| entry.key);
                if let Some(key) = key {
                    self.consoles.touch(key);
                }
            }
        }

        let snapshot = self.snapshot_session(cx);
        *self
            .last_saved_session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((0, snapshot));
        self.session_phase = SessionPhase::Active;
        cx.notify();
    }

    /// Whether the single tab that `tab` would restore for its connection or collection is open.
    fn owns_connection_tab(&self, tab: &SavedTab) -> bool {
        match tab {
            SavedTab::Sql { .. } => false,
            SavedTab::Document {
                connection_id,
                database,
                collection,
                ..
            } => self.mongo_panels.contains_key(&mongo_key(
                *connection_id,
                database.as_deref(),
                collection.as_deref(),
            )),
            _ => self.connection_panels.contains_key(&tab.connection_id()),
        }
    }

    /// Builds the panel of a saved tab without adding it to the dock.
    fn build_saved_tab(
        &mut self,
        profile: ConnectionProfile,
        tab: SavedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (PanelId, Arc<dyn BasePanelView>) {
        let connection_id = profile.id;
        match tab {
            SavedTab::Sql {
                ordinal,
                database,
                text,
                table_source,
                ..
            } => {
                let table_console = table_source.is_some();
                let ordinal = if self.consoles.iter_connection(connection_id).any(|entry| {
                    entry.ordinal == ordinal
                        && entry.value.panel.read(cx).table_source().is_some() == table_console
                }) {
                    self.next_console_ordinal(connection_id, table_console, cx)
                } else {
                    ordinal
                };
                let panel_profile = profile.clone();
                let panel_profiles = self.profiles.clone();
                let panel_connections = self.connections.clone();
                let panel = cx.new(|cx| {
                    SqlPanel::restored(
                        panel_profile,
                        panel_profiles,
                        panel_connections,
                        ordinal,
                        database,
                        text,
                        table_source,
                        window,
                        cx,
                    )
                });
                let panel_id = PanelId::from(panel.entity_id());
                let view = self.build_console(panel, connection_id, ordinal, window, cx);
                (panel_id, view)
            }
            SavedTab::Kv { db_index, .. } => {
                let panel_profile = profile.clone();
                let panel_profiles = self.profiles.clone();
                let panel_connections = self.connections.clone();
                let panel = cx.new(|cx| {
                    KvPanel::restored(
                        panel_profile,
                        panel_profiles,
                        panel_connections,
                        db_index,
                        window,
                        cx,
                    )
                });
                let open = OpenPanel::Kv(panel);
                let panel_id = PanelId::from(open.entity_id());
                let view = self.build_domain_tab(connection_id, open, window, cx);
                (panel_id, view)
            }
            SavedTab::Queue {
                vhost, exchanges, ..
            } => {
                let panel_profile = profile.clone();
                let panel_profiles = self.profiles.clone();
                let panel_connections = self.connections.clone();
                let panel = cx.new(|cx| {
                    QueuePanel::restored(
                        panel_profile,
                        panel_profiles,
                        panel_connections,
                        vhost,
                        exchanges,
                        window,
                        cx,
                    )
                });
                let open = OpenPanel::Queue(panel);
                let panel_id = PanelId::from(open.entity_id());
                let view = self.build_domain_tab(connection_id, open, window, cx);
                (panel_id, view)
            }
            SavedTab::Bucket { bucket, prefix, .. } => {
                let panel_profile = profile.clone();
                let panel_profiles = self.profiles.clone();
                let panel_connections = self.connections.clone();
                let panel = cx.new(|cx| {
                    BucketPanel::restored(
                        panel_profile,
                        panel_profiles,
                        panel_connections,
                        bucket,
                        prefix,
                        window,
                        cx,
                    )
                });
                let open = OpenPanel::Bucket(panel);
                let panel_id = PanelId::from(open.entity_id());
                let view = self.build_domain_tab(connection_id, open, window, cx);
                (panel_id, view)
            }
            SavedTab::CiCd { folder, job, .. } => {
                let panel_profile = profile.clone();
                let panel_profiles = self.profiles.clone();
                let panel_connections = self.connections.clone();
                let panel = cx.new(|cx| {
                    CiCdPanel::restored(
                        panel_profile,
                        panel_profiles,
                        panel_connections,
                        folder,
                        job,
                        window,
                        cx,
                    )
                });
                let open = OpenPanel::CiCd(panel);
                let panel_id = PanelId::from(open.entity_id());
                let view = self.build_domain_tab(connection_id, open, window, cx);
                (panel_id, view)
            }
            SavedTab::Document {
                database,
                collection,
                view,
                mode,
                filter,
                sort,
                projection,
                pipeline,
                ..
            } => {
                let panel_profile = profile.clone();
                let panel_profiles = self.profiles.clone();
                let panel_connections = self.connections.clone();
                let panel = cx.new(|cx| {
                    MongoPanel::restored(
                        panel_profile,
                        panel_profiles,
                        panel_connections,
                        database,
                        collection,
                        view,
                        mode,
                        filter,
                        sort,
                        projection,
                        pipeline,
                        window,
                        cx,
                    )
                });
                let open = OpenPanel::Mongo(panel);
                let panel_id = PanelId::from(open.entity_id());
                let view = self.build_domain_tab(connection_id, open, window, cx);
                (panel_id, view)
            }
            SavedTab::Summary { .. } => {
                let panel = cx.new(|cx| ConnectionPanel::new(profile.clone(), cx));
                let open = OpenPanel::Generic(panel);
                let panel_id = PanelId::from(open.entity_id());
                let view = self.build_domain_tab(connection_id, open, window, cx);
                (panel_id, view)
            }
        }
    }

    /// Schedules a debounced background save of the workspace session.
    ///
    /// Returning early while a timer is already pending makes continuous edits flush at a steady
    /// cadence instead of postponing the save until the user stops typing.
    fn mark_session_dirty(&mut self, cx: &mut Context<Self>) {
        if self.session_phase != SessionPhase::Active {
            return;
        }
        if self.session_save_task.is_some() {
            return;
        }

        let timer = cx.background_executor().timer(SESSION_SAVE_DEBOUNCE);
        self.session_save_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                this.session_save_task = None;
                if this.session_phase != SessionPhase::Active {
                    return;
                }
                let Some(store) = this.session_store.clone() else {
                    return;
                };
                let snapshot = this.snapshot_session(cx);
                if this.last_saved_is(&snapshot) {
                    return;
                }
                let seq = this.session_save_seq.fetch_add(1, Ordering::Relaxed) + 1;
                let last_saved = this.last_saved_session.clone();
                runtime::spawn_blocking_io(cx, move || {
                    let result = store.save(seq, &snapshot);
                    match result {
                        Ok(()) => {
                            Self::record_saved_session(&last_saved, seq, snapshot);
                            Ok(())
                        }
                        Err(err) => {
                            tracing::warn!("could not save workspace session: {err}");
                            Err(err)
                        }
                    }
                })
                .detach();
            });
        }));
    }

    /// Writes the current workspace session synchronously during quit or window release.
    fn flush_session(&self, cx: &App) {
        if self.session_phase != SessionPhase::Active {
            return;
        }
        let Some(store) = &self.session_store else {
            return;
        };
        let snapshot = self.snapshot_session(cx);
        if self.last_saved_is(&snapshot) {
            return;
        }
        let seq = self.session_save_seq.fetch_add(1, Ordering::Relaxed) + 1;
        match store.save(seq, &snapshot) {
            Ok(()) => {
                Self::record_saved_session(&self.last_saved_session, seq, snapshot);
            }
            Err(err) => {
                tracing::warn!("could not save workspace session: {err}");
            }
        }
    }

    /// Shows the welcome view while the center dock holds no visible panel, otherwise the dock.
    fn render_center(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.dock_area.read(cx).is_empty(DockPlacement::Center, cx) {
            self.render_welcome(cx)
        } else {
            self.dock_area.clone().into_any_element()
        }
    }

    /// First-run center view: product hero, starting actions and keyboard shortcuts.
    fn render_welcome(&self, cx: &mut Context<Self>) -> AnyElement {
        let shortcut_rows: [(&str, SharedString); 7] = [
            (
                "New connection",
                shortcuts::label(shortcuts::NEW_CONNECTION),
            ),
            (
                "New query console",
                shortcuts::label(shortcuts::NEW_QUERY_CONSOLE),
            ),
            ("Run query", shortcuts::label(shortcuts::RUN_QUERY)),
            ("Cancel query", "Esc".into()),
            ("Expand snippet", "Tab".into()),
            ("Completions", shortcuts::label(shortcuts::SHOW_COMPLETIONS)),
            ("Toggle theme", shortcuts::label(shortcuts::TOGGLE_THEME)),
        ];
        const BRAND_STRIP: [ServiceKind; 9] = [
            ServiceKind::Postgres,
            ServiceKind::Mssql,
            ServiceKind::MySql,
            ServiceKind::MongoDb,
            ServiceKind::Redis,
            ServiceKind::RabbitMq,
            ServiceKind::Kubernetes,
            ServiceKind::Minio,
            ServiceKind::Jenkins,
        ];

        let theme = cx.theme().clone();

        let brand_strip = h_flex()
            .items_center()
            .justify_center()
            .gap(px(10.))
            .children(
                BRAND_STRIP
                    .into_iter()
                    .map(|kind| service_brand_icon(kind, px(16.))),
            );

        let hero = v_flex()
            .items_center()
            .gap_2()
            .child(img(brand::LOGO_PATH).size(px(40.)).flex_shrink_0())
            .child(div().text_2xl().font_semibold().child("Kestrel"))
            .child(
                div()
                    .text_sm()
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child("Native workspace for databases, queues, Kubernetes, and CI/CD."),
            )
            .child(brand_strip);

        let get_started = v_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_5()
            .rounded(px(10.))
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .debug_selector(|| "welcome-get-started".to_string())
            .child(div().text_sm().font_semibold().child("Get started"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Open a saved connection from the sidebar, or add a new one."),
            )
            .child(
                Button::new("welcome-new-connection")
                    .debug_selector(|| "welcome-new-connection".to_string())
                    .primary()
                    .icon(IconName::Plus)
                    .label("New Connection")
                    .w_full()
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(NewConnection), cx);
                    }),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("welcome-import-datagrip")
                            .debug_selector(|| "welcome-import-datagrip".to_string())
                            .small()
                            .outline()
                            .label("Import from DataGrip")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_datagrip_import_dialog(window, cx);
                            })),
                    )
                    .child(
                        Button::new("welcome-import-dbeaver")
                            .debug_selector(|| "welcome-import-dbeaver".to_string())
                            .small()
                            .outline()
                            .label("Import from DBeaver")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_dbeaver_import_dialog(window, cx);
                            })),
                    ),
            );

        let mut shortcut_list = v_flex().w_full().min_w_0().gap_2();
        for (label, keys) in shortcut_rows {
            shortcut_list = shortcut_list.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(5.))
                            .bg(theme.background)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.foreground)
                            .child(keys),
                    ),
            );
        }

        let keyboard = v_flex()
            .flex_1()
            .min_w_0()
            .gap_3()
            .p_5()
            .rounded(px(10.))
            .bg(theme.secondary)
            .border_1()
            .border_color(theme.border)
            .debug_selector(|| "welcome-shortcuts".to_string())
            .child(div().text_sm().font_semibold().child("Keyboard Shortcuts"))
            .child(shortcut_list);

        let content = v_flex().w_full().max_w(px(680.)).gap_6().child(hero).child(
            h_flex()
                .w_full()
                .items_start()
                .gap_4()
                .child(get_started)
                .child(keyboard),
        );

        v_flex()
            .id("welcome-panel")
            .debug_selector(|| "welcome-panel".to_string())
            .size_full()
            .overflow_y_scroll()
            .items_center()
            .justify_center()
            .p_8()
            .child(fade_slide_in("welcome-hero", content))
            .into_any_element()
    }

    /// Renders the center column: a single full-height island, or for an active SQL console an
    /// editor island and a separate result island (below by default, or to the right when
    /// [`ResultSplitOrientation::Right`] is active) with a canvas gutter between them.
    fn render_center_column(&self, cx: &mut Context<Self>) -> AnyElement {
        let active_panel_id = self.center_tabs(None, cx).1;
        let Some(console) = active_panel_id.and_then(|panel_id| {
            self.consoles
                .iter()
                .find(|entry| entry.value.panel_id == panel_id)
        }) else {
            return islands::island("center-island", islands::RADIUS, self.render_center(cx), cx)
                .into_any_element();
        };
        let center_view = self.render_center(cx);
        let result_view = console.value.result_view.clone();
        match self.sql_result_orientation {
            ResultSplitOrientation::Bottom => {
                let split_state = console.value.panel.read(cx).split_state();
                v_resizable("workspace-sql-result-split")
                    .with_state(&split_state)
                    .with_handle_appearance(islands::gutter_handle())
                    .child(
                        resizable_panel().size_range(px(40.)..Pixels::MAX).child(
                            div()
                                .size_full()
                                .pb(islands::HALF_GAP)
                                .child(islands::island(
                                    "center-island",
                                    islands::RADIUS,
                                    center_view,
                                    cx,
                                )),
                        ),
                    )
                    .child(
                        resizable_panel()
                            .size(px(220.))
                            .size_range(px(40.)..Pixels::MAX)
                            .child(
                                div()
                                    .size_full()
                                    .pt(islands::HALF_GAP)
                                    .child(islands::island(
                                        "sql-result-island",
                                        islands::RADIUS,
                                        result_view,
                                        cx,
                                    )),
                            ),
                    )
                    .into_any_element()
            }
            ResultSplitOrientation::Right => {
                let split_state = console.value.panel.read(cx).horizontal_split_state();
                h_resizable("workspace-sql-result-split-h")
                    .with_state(&split_state)
                    .with_handle_appearance(islands::gutter_handle())
                    .child(
                        resizable_panel().size_range(px(40.)..Pixels::MAX).child(
                            div()
                                .size_full()
                                .pr(islands::HALF_GAP)
                                .child(islands::island(
                                    "center-island",
                                    islands::RADIUS,
                                    center_view,
                                    cx,
                                )),
                        ),
                    )
                    .child(
                        resizable_panel()
                            .size(px(420.))
                            .size_range(px(160.)..Pixels::MAX)
                            .child(
                                div()
                                    .size_full()
                                    .pl(islands::HALF_GAP)
                                    .child(islands::island(
                                        "sql-result-island",
                                        islands::RADIUS,
                                        result_view,
                                        cx,
                                    )),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    /// Toggles the SQL result dock between the bottom and right of the console.
    fn toggle_sql_result_orientation(&mut self, cx: &mut Context<Self>) {
        let next = match self.sql_result_orientation {
            ResultSplitOrientation::Bottom => ResultSplitOrientation::Right,
            ResultSplitOrientation::Right => ResultSplitOrientation::Bottom,
        };
        self.set_sql_result_orientation(next, cx);
    }

    fn set_sql_result_orientation(
        &mut self,
        orientation: ResultSplitOrientation,
        cx: &mut Context<Self>,
    ) {
        if self.sql_result_orientation == orientation {
            return;
        }
        self.sql_result_orientation = orientation;
        let panels: Vec<_> = self
            .consoles
            .iter()
            .map(|entry| entry.value.panel.clone())
            .collect();
        for panel in panels {
            panel.update(cx, |panel, cx| {
                panel.set_result_orientation(orientation, cx)
            });
        }
        self.mark_session_dirty(cx);
        cx.notify();
    }

    /// Renders the center island and, when open, the right-side Copilot island beside it.
    fn render_center_and_copilot(&self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(anim) = self.copilot_animating {
            let (from, to) = match anim {
                CopilotAnim::Opening => (px(0.), self.copilot_width),
                CopilotAnim::Closing => (self.copilot_width, px(0.)),
            };
            return h_flex()
                .size_full()
                .min_h_0()
                .min_w_0()
                .gap(islands::GAP)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_column(cx)),
                )
                .child(
                    div()
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(islands::island(
                            "copilot-island",
                            islands::RADIUS,
                            self.copilot.clone(),
                            cx,
                        ))
                        .with_animation(
                            ("copilot-width-anim", self.copilot_anim_seq),
                            Animation::new(COPILOT_TOGGLE_ANIMATION).with_easing(ease_out_quint()),
                            move |el, t| el.w(from + (to - from) * t),
                        ),
                )
                .into_any_element();
        }

        if !self.copilot_open {
            return self.render_center_column(cx);
        }

        let workspace = cx.weak_entity();
        h_resizable("workspace-copilot-split")
            .with_state(&self.copilot_state)
            .with_handle_appearance(islands::gutter_handle())
            .on_resize(move |state, _window, cx| {
                let Some(width) = state.read(cx).sizes().last().copied() else {
                    return;
                };
                let width = clamp_copilot_width(width);
                let _ = workspace.update(cx, |this, cx| {
                    if this.copilot_width != width {
                        this.copilot_width = width;
                        this.mark_session_dirty(cx);
                    }
                });
            })
            .child(
                resizable_panel().child(
                    div()
                        .size_full()
                        .pr(islands::HALF_GAP)
                        .child(self.render_center_column(cx)),
                ),
            )
            .child(
                resizable_panel()
                    .size(self.copilot_width)
                    .size_range(COPILOT_MIN_WIDTH..COPILOT_MAX_WIDTH)
                    .child(
                        div()
                            .size_full()
                            .pl(islands::HALF_GAP)
                            .child(islands::island(
                                "copilot-island",
                                islands::RADIUS,
                                self.copilot.clone(),
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    /// Keeps the open-panel registries in line with the dock after a layout change.
    ///
    /// Panels can leave the dock without going through [`Self::close_tab`] (a drag close or a
    /// dialog closing its tab, for example), so every layout pass prunes stale entries and hands
    /// focus back to the workspace whenever the center becomes empty.
    fn on_dock_layout_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stale_terminals: Vec<EntityId> = {
            let dock = self.dock_area.read(cx);
            self.log_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());
            self.resource_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());
            self.diagram_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());
            self.mongo_panels
                .retain(|_, tab| dock.panel(tab.panel_id()).is_some());

            let stale_terminals = self
                .terminal_panels
                .iter()
                .filter(|(_, tab)| dock.panel(tab.panel_id()).is_none())
                .map(|(id, _)| *id)
                .collect();

            let stale_connections: Vec<Uuid> = self
                .connection_panels
                .iter()
                .filter(|(_, tab)| dock.panel(tab.panel_id()).is_none())
                .map(|(id, _)| *id)
                .collect();
            for id in stale_connections {
                self.connection_panels.remove(&id);
            }

            let stale_consoles: Vec<EntityId> = self
                .consoles
                .iter()
                .filter(|entry| dock.panel(entry.value.panel_id).is_none())
                .map(|entry| entry.key)
                .collect();
            for key in stale_consoles {
                self.consoles.remove(key);
            }
            stale_terminals
        };
        for id in stale_terminals {
            if let Some(OpenTab {
                panel: OpenPanel::Terminal(panel),
                ..
            }) = self.terminal_panels.remove(&id)
            {
                panel.update(cx, |panel, cx| panel.shutdown(cx));
            }
        }

        if self.dock_area.read(cx).is_empty(DockPlacement::Center, cx) {
            self.focus_handle.focus(window, cx);
        }
        self.sync_copilot_context(cx);
        cx.notify();
    }

    /// Requests that the named connection be opened and its sample query run once loaded.
    ///
    /// This powers the `KESTREL_DEMO=1` visual verification mode: the profile reload is
    /// asynchronous, so the request is retried from the profile-list subscription.
    pub fn open_demo_connection(
        &mut self,
        connection_name: impl Into<String>,
        sql: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_request = Some(DemoRequest {
            connection_name: connection_name.into(),
            sql: Some(sql.into()),
            mongo_collection: None,
        });
        self.try_open_demo(window, cx);
    }

    /// Requests that the named connection be opened in its domain panel.
    ///
    /// Used by the `KESTREL_DEMO_VIEW` visual verification mode for the Redis, RabbitMQ, MinIO
    /// and Jenkins panels, which do not run a SQL query.
    pub fn open_demo_panel(
        &mut self,
        connection_name: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_request = Some(DemoRequest {
            connection_name: connection_name.into(),
            sql: None,
            mongo_collection: None,
        });
        self.try_open_demo(window, cx);
    }

    /// Requests that the named MongoDB collection be opened in its document panel.
    ///
    /// Used by `KESTREL_DEMO_VIEW=mongodb` so the demo lands directly on a collection browser.
    pub fn open_demo_mongo_collection(
        &mut self,
        connection_name: impl Into<String>,
        database: impl Into<String>,
        collection: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_request = Some(DemoRequest {
            connection_name: connection_name.into(),
            sql: None,
            mongo_collection: Some((database.into(), collection.into())),
        });
        self.try_open_demo(window, cx);
    }

    /// Requests the demo log panel without requiring the cluster to be connected yet.
    ///
    /// The request waits for the profile list and the live session; `open_demo_logs_with_focus`
    /// controls whether the log tab steals focus from the SQL console.
    pub fn open_demo_logs(
        &mut self,
        connection_name: impl Into<String>,
        namespace: impl Into<String>,
        pod_name: impl Into<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_demo_logs_with_focus(connection_name, namespace, pod_name, true, window, cx);
    }

    /// Like [`Self::open_demo_logs`], but keeps the SQL console focused when `focus` is false.
    pub fn open_demo_logs_with_focus(
        &mut self,
        connection_name: impl Into<String>,
        namespace: impl Into<String>,
        pod_name: impl Into<String>,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_log_request = Some(DemoLogRequest {
            connection_name: connection_name.into(),
            namespace: namespace.into(),
            pod_name: pod_name.into(),
            focus,
        });
        self.try_open_demo(window, cx);
    }

    /// Requests a demo Kubernetes terminal tab once the profile list has loaded.
    pub fn open_demo_terminal(
        &mut self,
        connection_name: impl Into<String>,
        namespace: Option<impl Into<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.demo_terminal_request = Some(DemoTerminalRequest {
            connection_name: connection_name.into(),
            namespace: namespace.map(Into::into),
        });
        self.try_open_demo(window, cx);
    }

    fn try_open_demo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut sql_connection = None;
        if let Some(request) = self.demo_request.clone()
            && let Some(id) = self
                .profiles
                .read(cx)
                .profiles
                .iter()
                .find(|profile| profile.name == request.connection_name)
                .map(|profile| profile.id)
        {
            self.demo_request = None;
            let sql = request.sql.clone();
            if sql.is_some() {
                // Expand env group → connection → database → public → Tables in the explorer and
                // select the first relation, connecting the session on the way.
                self.explorer
                    .update(cx, |explorer, cx| explorer.reveal_connection(id, true, cx));
            }
            if let Some((database, collection)) = request.mongo_collection.clone() {
                self.open_mongo_collection(
                    id,
                    Some(database),
                    TableRef {
                        schema: None,
                        name: collection,
                        kind: "collection".to_string(),
                        row_estimate: None,
                    },
                    window,
                    cx,
                );
            } else {
                self.open_connection(id, window, cx);
            }

            if let Some(sql) = sql {
                self.with_sql_panel(id, cx, |panel, cx| {
                    panel.queue_demo_query(sql, window, cx);
                });
                sql_connection = Some(id);
                self.demo_sql_connection = Some(id);
            }
        }

        self.try_open_demo_terminal(window, cx);

        let focus_logs = self
            .demo_log_request
            .as_ref()
            .is_none_or(|request| request.focus);
        let opened_logs = self.try_open_demo_logs(window, cx);
        // Opening a tab activates it, so a demo that should land on the SQL console re-selects
        // that tab after the log panel exists. The log request is kept when the connection is not
        // ready yet and retried from the connection event; the last demo SQL connection is
        // remembered so that later retry still knows where to hand focus back.
        if opened_logs
            && !focus_logs
            && let Some(id) = sql_connection.or(self.demo_sql_connection)
        {
            self.select_connection_panel(id, window, cx);
        }
    }

    /// Opens the pending demo terminal tab once its connection profile has loaded.
    fn try_open_demo_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(request) = self.demo_terminal_request.clone() else {
            return false;
        };
        let Some(id) = self
            .profiles
            .read(cx)
            .profiles
            .iter()
            .find(|profile| profile.name == request.connection_name)
            .map(|profile| profile.id)
        else {
            return false;
        };
        self.demo_terminal_request = None;
        self.request_terminal_launch(id, request.namespace, TerminalAction::Embedded, window, cx);
        true
    }

    /// Opens the pending demo log panel once its connection is ready.
    fn try_open_demo_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(request) = self.demo_log_request.clone() else {
            return false;
        };
        let Some(id) = self
            .profiles
            .read(cx)
            .profiles
            .iter()
            .find(|profile| profile.name == request.connection_name)
            .map(|profile| profile.id)
        else {
            return false;
        };
        if self.connections.read(cx).logs(id).is_none() {
            self.connections
                .update(cx, |manager, cx| manager.ensure_connected(id, cx));
            return false;
        }

        self.demo_log_request = None;
        let target = LogTarget {
            kind: Some(ResourceKind::Pod),
            namespace: Some(request.namespace.clone()),
            name: request.pod_name.clone(),
            container: None,
        };
        let title = format!("{}/{}", request.namespace, request.pod_name);
        self.open_logs(id, target, title, request.focus, window, cx);
        true
    }

    /// Selects a dock tab, zooming out first when its group is hidden behind a zoomed one.
    fn select_dock_panel(
        &mut self,
        panel_id: PanelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dock_area.update(cx, |area, cx| {
            let hidden = area
                .zoomed_group()
                .is_some_and(|zoomed| panel_group(area, panel_id) != Some(zoomed));
            if hidden {
                area.set_zoomed_out(window, cx);
            }
            area.select_panel(panel_id, window, cx);
        });
        self.on_center_panel_used(panel_id, cx);
    }

    /// Adds a panel to the center region, zooming out first when its group would be hidden.
    fn add_center_panel(
        &mut self,
        panel_view: Arc<dyn BasePanelView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_id = panel_view.panel_id(cx);
        self.dock_area.update(cx, |area, cx| {
            let hidden = area
                .zoomed_group()
                .is_some_and(|zoomed| center_merge_group(area) != Some(zoomed));
            if hidden {
                area.set_zoomed_out(window, cx);
            }
            area.add_panel_view(panel_view, DockPlacement::Center, None, window, cx);
        });
        self.last_center_panel =
            panel_group(self.dock_area.read(cx), panel_id).map(|group| (panel_id, group));
    }

    fn select_connection_panel(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel_id) = self
            .consoles
            .most_recent(id)
            .map(|entry| entry.value.panel_id)
        else {
            return;
        };
        self.select_dock_panel(panel_id, window, cx);
    }

    /// Opens or focuses the log panel of a resource target.
    fn open_logs(
        &mut self,
        connection_id: Uuid,
        target: LogTarget,
        title: String,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = log_key(connection_id, &target);
        if let Some(tab) = self.log_panels.get(&key) {
            let panel_id = PanelId::from(tab.panel.entity_id());
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                if focus {
                    self.select_dock_panel(panel_id, window, cx);
                }
                return;
            }
            self.log_panels.remove(&key);
        }

        let Some(provider) = self.connections.read(cx).logs(connection_id) else {
            return;
        };
        let profile = self.profiles.read(cx).profile(connection_id).cloned();
        let connection_color = profile.as_ref().and_then(|profile| profile.color);
        let profile_kind = profile.as_ref().map(|profile| profile.kind);
        let source = LogSource {
            connection_id,
            title: SharedString::from(title),
            provider,
            target,
            follow: true,
            tail_lines: Some(500),
        };
        let panel = cx.new(|cx| {
            LogPanel::new_with_profile_kind(source, connection_color, profile_kind, window, cx)
        });
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, _panel, event: &LogPanelEvent, window, cx| match event {
                LogPanelEvent::OpenTerminal {
                    connection_id,
                    namespace,
                } => {
                    this.request_terminal_launch(
                        *connection_id,
                        namespace.clone(),
                        TerminalAction::Embedded,
                        window,
                        cx,
                    );
                }
            },
        );
        let panel_view = panel_handle(panel.clone());
        self.log_panels.insert(
            key,
            OpenTab {
                panel: OpenPanel::Log(panel),
                _subscription: Some(subscription),
            },
        );
        self.add_center_panel(panel_view, window, cx);
    }

    /// Opens or focuses the YAML / Describe viewer of a resource.
    fn open_resource(
        &mut self,
        connection_id: Uuid,
        reference: ResourceRef,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = resource_key(connection_id, &reference);
        if let Some(tab) = self.resource_panels.get(&key) {
            let panel_id = PanelId::from(tab.panel.entity_id());
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                if focus {
                    self.select_dock_panel(panel_id, window, cx);
                }
                return;
            }
            self.resource_panels.remove(&key);
        }

        let Some(provider) = self.connections.read(cx).resources(connection_id) else {
            return;
        };
        let connection_color = self
            .profiles
            .read(cx)
            .profile(connection_id)
            .and_then(|profile| profile.color);
        let panel = cx
            .new(|cx| ResourcePanel::new(connection_id, provider, reference, connection_color, cx));
        let panel_view = panel_handle(panel.clone());
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, _, event: &ResourcePanelEvent, window, cx| match event {
                ResourcePanelEvent::OpenCopilot { focus, prompt } => {
                    this.open_copilot_for_focus(focus.clone(), Some(prompt.clone()), window, cx);
                }
                ResourcePanelEvent::OpenTerminal {
                    connection_id,
                    namespace,
                } => {
                    this.request_terminal_launch(
                        *connection_id,
                        namespace.clone(),
                        TerminalAction::Embedded,
                        window,
                        cx,
                    );
                }
            },
        );
        self.resource_panels.insert(
            key,
            OpenTab {
                panel: OpenPanel::Resource(panel),
                _subscription: Some(subscription),
            },
        );
        self.add_center_panel(panel_view, window, cx);
    }

    /// Whether the installed terminal backend is a simulated demo/test backend.
    fn terminal_simulated(cx: &App) -> bool {
        TerminalServices::global(cx).is_some_and(|services| services.backend.simulated())
    }

    fn terminal_read_only_message() -> &'static str {
        "A shell can't enforce Read-Only. Turn it off on this connection first."
    }

    fn terminal_context_label(profile: &ConnectionProfile) -> String {
        match &profile.auth {
            AuthMethod::Kubeconfig { context, .. } if !context.trim().is_empty() => {
                context.trim().to_string()
            }
            _ if !profile.host.trim().is_empty() => profile.host.trim().to_string(),
            _ => "default".to_string(),
        }
    }

    fn terminal_namespace_label(profile: &ConnectionProfile, namespace: Option<&str>) -> String {
        namespace
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .or_else(|| {
                profile
                    .database
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "context default".to_string())
    }

    fn terminal_profile_matches(left: &ConnectionProfile, right: &ConnectionProfile) -> bool {
        left.kind == right.kind
            && left.host == right.host
            && left.port == right.port
            && left.auth == right.auth
            && left.database == right.database
            && left.name == right.name
            && left.environment == right.environment
            && left.read_only == right.read_only
            && left.tls == right.tls
    }

    fn set_terminal_status_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        let message = StatusMessage::error(message);
        self.profiles
            .update(cx, |model, cx| model.set_status(message, cx));
        cx.notify();
    }

    /// Runs the unified safety gate for opening, restarting or externally launching a terminal.
    fn request_terminal_launch(
        &mut self,
        connection_id: Uuid,
        namespace: Option<String>,
        action: TerminalAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            self.set_terminal_status_error(
                "Connection profile no longer exists — terminal cancelled",
                cx,
            );
            return;
        };
        if profile.kind != ServiceKind::Kubernetes {
            self.set_terminal_status_error(
                "Interactive terminals are only available for Kubernetes connections",
                cx,
            );
            return;
        }

        let simulated = Self::terminal_simulated(cx);
        if simulated {
            if matches!(action, TerminalAction::External) {
                self.set_terminal_status_error("External terminals are disabled in demo mode", cx);
                return;
            }
            self.run_terminal_action(action, profile, namespace, simulated, window, cx);
            return;
        }

        if profile.read_only {
            match action {
                TerminalAction::Embedded => {
                    self.open_blocked_terminal_tab(profile, namespace, window, cx);
                }
                TerminalAction::External => {
                    self.set_terminal_status_error(Self::terminal_read_only_message(), cx);
                }
                TerminalAction::Restart(panel) => {
                    self.next_terminal_restart_generation(panel.entity_id());
                    panel.update(cx, |panel, cx| panel.restart_with_profile(profile, cx));
                }
            }
            return;
        }

        if env_style::requires_write_confirmation(profile.environment, profile.read_only) {
            self.open_terminal_confirm_dialog(profile, namespace, action, window, cx);
            return;
        }

        self.run_terminal_action(action, profile, namespace, simulated, window, cx);
    }

    fn run_terminal_action(
        &mut self,
        action: TerminalAction,
        profile: ConnectionProfile,
        namespace: Option<String>,
        simulated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            TerminalAction::Embedded => {
                self.spawn_embedded_terminal(profile, namespace, simulated, window, cx);
            }
            TerminalAction::External => {
                self.spawn_external_terminal(profile, namespace, cx);
            }
            TerminalAction::Restart(panel) => {
                self.restart_embedded_terminal(panel, profile, namespace, simulated, window, cx);
            }
        }
    }

    /// Allocates the next restart generation for a terminal panel.
    fn next_terminal_restart_generation(&mut self, panel_id: EntityId) -> u64 {
        let generation = self
            .terminal_restart_generations
            .entry(panel_id)
            .or_insert(0);
        *generation = generation.wrapping_add(1);
        *generation
    }

    /// Stops the old shell, resolves a fresh [`ShellContext`] off the UI thread and restarts.
    ///
    /// Stale async results are discarded when the panel was closed or a newer restart started.
    fn restart_embedded_terminal(
        &mut self,
        panel: Entity<K8sTerminalPanel>,
        profile: ConnectionProfile,
        namespace: Option<String>,
        simulated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        panel.update(cx, |panel, cx| panel.shutdown(cx));

        let panel_id = panel.entity_id();
        let generation = self.next_terminal_restart_generation(panel_id);

        let Some(factory) = AppServices::global(cx).providers.get(profile.kind) else {
            self.set_terminal_status_error("Kubernetes provider is not registered", cx);
            return;
        };
        let secrets = AppServices::global(cx).secrets.clone();
        let context_profile = profile.clone();
        let context_namespace = namespace;
        let task = runtime::spawn_blocking_io(cx, move || -> CoreResult<ShellContext> {
            let ns = context_namespace
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            factory.shell_context(&context_profile, secrets.as_ref(), ns)
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.terminal_panels.contains_key(&panel_id)
                    || this.terminal_restart_generations.get(&panel_id).copied() != Some(generation)
                {
                    return;
                }
                match outcome {
                    Ok(context) => {
                        let Some(live) = this.profiles.read(cx).profile(profile.id).cloned() else {
                            this.set_terminal_status_error(
                                "Connection profile was deleted — terminal cancelled",
                                cx,
                            );
                            return;
                        };
                        if live.kind != ServiceKind::Kubernetes {
                            this.set_terminal_status_error(
                                "Connection changed — terminal cancelled",
                                cx,
                            );
                            return;
                        }
                        if !simulated
                            && (live.read_only || !Self::terminal_profile_matches(&profile, &live))
                        {
                            this.set_terminal_status_error(
                                "Connection changed — terminal cancelled",
                                cx,
                            );
                            return;
                        }
                        panel.update(cx, |panel, cx| {
                            panel.restart_with(live, context, window, cx);
                        });
                    }
                    Err(error) => {
                        this.set_terminal_status_error(
                            format!("Could not prepare terminal shell: {error}"),
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    /// Opens the production confirmation gating every shell action on a writable Prod cluster.
    fn open_terminal_confirm_dialog(
        &mut self,
        profile: ConnectionProfile,
        namespace: Option<String>,
        action: TerminalAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = Self::terminal_context_label(&profile);
        let namespace_label = Self::terminal_namespace_label(&profile, namespace.as_deref());
        let preview = format!(
            "Cluster: {}\nContext: {}\nNamespace: {}",
            profile.name, context, namespace_label
        );
        let database = Some(format!("{context} · {namespace_label}"));
        let mut warning = "Commands run directly against Production.".to_string();
        if matches!(action, TerminalAction::External) {
            warning.push_str(" Already-open external shells cannot be revoked by Kestrel.");
        }
        let labels = dialogs::ProdConfirmLabels::new("Open Production Shell", "Open Shell");
        let snapshot = profile.clone();
        let connection_name = profile.name.clone();
        let workspace = cx.entity().downgrade();
        dialogs::open_prod_write_confirm_dialog_with_labels(
            connection_name,
            database,
            preview,
            None,
            Some(warning),
            labels,
            move |window, cx| {
                let snapshot = snapshot.clone();
                let namespace = namespace.clone();
                let action = action.clone();
                let _ = workspace.update(cx, |this, cx| {
                    this.confirm_terminal_launch(snapshot, namespace, action, window, cx);
                });
            },
            window,
            cx,
        );
        cx.notify();
    }

    /// Re-validates the live profile after the production confirmation callback fires.
    fn confirm_terminal_launch(
        &mut self,
        snapshot: ConnectionProfile,
        namespace: Option<String>,
        action: TerminalAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.profiles.read(cx).profile(snapshot.id).cloned() else {
            self.set_terminal_status_error(
                "Connection profile was deleted — terminal cancelled",
                cx,
            );
            return;
        };
        if live.kind != ServiceKind::Kubernetes {
            self.set_terminal_status_error("Connection changed — terminal cancelled", cx);
            return;
        }
        if live.read_only {
            self.set_terminal_status_error(Self::terminal_read_only_message(), cx);
            return;
        }
        if !Self::terminal_profile_matches(&snapshot, &live) {
            self.set_terminal_status_error("Connection changed — terminal cancelled", cx);
            return;
        }
        let simulated = Self::terminal_simulated(cx);
        self.run_terminal_action(action, live, namespace, simulated, window, cx);
    }

    fn open_blocked_terminal_tab(
        &mut self,
        profile: ConnectionProfile,
        namespace: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context = ShellContext {
            kubeconfig: String::new(),
            context: Self::terminal_context_label(&profile),
            namespace: Self::terminal_namespace_label(&profile, namespace.as_deref()),
            warnings: Vec::new(),
        };
        self.open_terminal_tab(profile, context, namespace, false, window, cx);
    }

    fn spawn_embedded_terminal(
        &mut self,
        profile: ConnectionProfile,
        namespace: Option<String>,
        simulated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(factory) = AppServices::global(cx).providers.get(profile.kind) else {
            self.set_terminal_status_error("Kubernetes provider is not registered", cx);
            return;
        };
        let secrets = AppServices::global(cx).secrets.clone();
        let context_profile = profile.clone();
        let context_namespace = namespace.clone();
        let task = runtime::spawn_blocking_io(cx, move || -> CoreResult<ShellContext> {
            let ns = context_namespace
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            factory.shell_context(&context_profile, secrets.as_ref(), ns)
        });
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, window, cx| match outcome {
                Ok(context) => {
                    let Some(live) = this.profiles.read(cx).profile(profile.id).cloned() else {
                        this.set_terminal_status_error(
                            "Connection profile was deleted — terminal cancelled",
                            cx,
                        );
                        return;
                    };
                    if live.kind != ServiceKind::Kubernetes {
                        this.set_terminal_status_error(
                            "Connection changed — terminal cancelled",
                            cx,
                        );
                        return;
                    }
                    if !simulated
                        && (live.read_only || !Self::terminal_profile_matches(&profile, &live))
                    {
                        this.set_terminal_status_error(
                            "Connection changed — terminal cancelled",
                            cx,
                        );
                        return;
                    }
                    this.open_terminal_tab(live, context, namespace, simulated, window, cx);
                }
                Err(error) => {
                    this.set_terminal_status_error(
                        format!("Could not prepare terminal shell: {error}"),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn open_terminal_tab(
        &mut self,
        profile: ConnectionProfile,
        context: ShellContext,
        requested_namespace: Option<String>,
        simulated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self
            .terminal_panels
            .values()
            .filter(|tab| {
                matches!(
                    &tab.panel,
                    OpenPanel::Terminal(panel) if panel.read(cx).profile().id == profile.id
                )
            })
            .count();
        let ordinal = existing + 1;
        let title = if ordinal <= 1 {
            profile.name.clone()
        } else {
            format!("{} ({ordinal})", profile.name)
        };

        let panel_profile = profile.clone();
        let panel_context = context.clone();
        let panel_namespace = requested_namespace.clone();
        let panel = cx.new(|cx| {
            if simulated {
                K8sTerminalPanel::new_with_simulated_read_only_and_requested_namespace(
                    panel_profile,
                    panel_context,
                    panel_namespace,
                    cx,
                )
            } else {
                K8sTerminalPanel::new_with_requested_namespace(
                    panel_profile,
                    panel_context,
                    panel_namespace,
                    cx,
                )
            }
        });
        panel.update(cx, |panel, cx| panel.set_tab_title(title, cx));

        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, panel, event: &K8sTerminalEvent, window, cx| match event {
                K8sTerminalEvent::OpenExternal {
                    connection_id,
                    namespace,
                } => {
                    this.request_terminal_launch(
                        *connection_id,
                        namespace.clone(),
                        TerminalAction::External,
                        window,
                        cx,
                    );
                }
                K8sTerminalEvent::EditConnection(id) => {
                    if let Some(profile) = this.profiles.read(cx).profile(*id).cloned() {
                        this.open_edit_connection_dialog(profile, window, cx);
                    }
                }
                K8sTerminalEvent::RequestRestart => {
                    let id = panel.read(cx).profile().id;
                    let namespace = panel.read(cx).requested_namespace().map(str::to_string);
                    this.request_terminal_launch(
                        id,
                        namespace,
                        TerminalAction::Restart(panel.clone()),
                        window,
                        cx,
                    );
                }
            },
        );

        let panel_view = panel_handle(panel.clone());
        self.terminal_panels.insert(
            panel.entity_id(),
            OpenTab {
                panel: OpenPanel::Terminal(panel),
                _subscription: Some(subscription),
            },
        );
        self.add_center_panel(panel_view, window, cx);
        cx.notify();
    }

    fn spawn_external_terminal(
        &mut self,
        profile: ConnectionProfile,
        namespace: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(services) = TerminalServices::global(cx).cloned() else {
            self.set_terminal_status_error("Terminal services are not configured", cx);
            return;
        };
        if services.backend.simulated() {
            self.set_terminal_status_error("External terminals are disabled in demo mode", cx);
            return;
        }
        let Some(factory) = AppServices::global(cx).providers.get(profile.kind) else {
            self.set_terminal_status_error("Kubernetes provider is not registered", cx);
            return;
        };
        let secrets = AppServices::global(cx).secrets.clone();
        let task = runtime::spawn_blocking_io(cx, move || -> CoreResult<()> {
            let ns = namespace
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let context = factory.shell_context(&profile, secrets.as_ref(), ns)?;
            if let Err(error) = sweep_stale_sessions() {
                tracing::warn!(error = %error, "could not sweep stale terminal sessions");
            }
            let mut prepared = prepare_external_shell(&profile.name, &context, None)?;
            match services.launcher.launch(&prepared) {
                Ok(()) => Ok(()),
                Err(error) => {
                    prepared.cleanup();
                    Err(error)
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| match outcome {
                Ok(()) => {
                    this.ensure_external_sweeper(cx);
                    cx.notify();
                }
                Err(error) => {
                    this.set_terminal_status_error(
                        format!("Could not open external terminal: {error}"),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn ensure_external_sweeper(&mut self, cx: &mut Context<Self>) {
        if self.external_sweep_task.is_some() {
            return;
        }
        self.external_sweep_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(60))
                    .await;
                let alive = this
                    .update(cx, |_this, cx| {
                        runtime::spawn_blocking_io(cx, || -> CoreResult<()> {
                            if let Err(error) = sweep_stale_sessions() {
                                tracing::warn!(
                                    error = %error,
                                    "could not sweep stale terminal sessions"
                                );
                            }
                            Ok(())
                        })
                        .detach();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));
    }

    /// Shuts down every open embedded terminal session during application quit.
    pub fn shutdown_terminals(&mut self, cx: &mut Context<Self>) {
        let panels: Vec<Entity<K8sTerminalPanel>> = self
            .terminal_panels
            .values()
            .filter_map(|tab| match &tab.panel {
                OpenPanel::Terminal(panel) => Some(panel.clone()),
                _ => None,
            })
            .collect();
        for panel in panels {
            panel.update(cx, |panel, cx| panel.shutdown(cx));
        }
        cx.notify();
    }

    /// Opens or focuses the ER diagram tab identified by connection, database and scope.
    fn open_diagram(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        scope: DiagramScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_registered_sql_provider(connection_id, cx) {
            return;
        }
        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let key = diagram_key(connection_id, database.as_deref(), &scope);
        if let Some(tab) = self.diagram_panels.get(&key) {
            let panel_id = tab.panel_id();
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                self.select_dock_panel(panel_id, window, cx);
                return;
            }
            self.diagram_panels.remove(&key);
        }

        let connections = self.connections.clone();
        let db_for_connect = database.clone();
        let id = profile.id;
        self.connections
            .update(cx, |manager, cx| match db_for_connect {
                Some(database) => manager.ensure_database_connected(id, database, cx),
                None => manager.ensure_connected(id, cx),
            });

        let panel =
            cx.new(|cx| DiagramPanel::new(profile, connections, database, scope, window, cx));
        let panel_view = panel_handle(panel.clone());
        let subscription = cx.subscribe_in(
            &panel,
            window,
            |this, panel, event: &DiagramPanelEvent, _window, cx| match event {
                DiagramPanelEvent::Closed(_) => {
                    this.diagram_panels
                        .retain(|_, tab| tab.panel.entity_id() != panel.entity_id());
                    cx.notify();
                }
                DiagramPanelEvent::TitleChanged => {
                    this.dock_area.update(cx, |_, cx| cx.notify());
                }
            },
        );
        self.diagram_panels.insert(
            key,
            OpenTab {
                panel: OpenPanel::Diagram(panel),
                _subscription: Some(subscription),
            },
        );
        self.add_center_panel(panel_view, window, cx);
    }

    /// Whether `connection_id` names a SQL connection whose provider is registered.
    fn has_registered_sql_provider(&self, connection_id: Uuid, cx: &App) -> bool {
        let Some(profile) = self.profiles.read(cx).profile(connection_id) else {
            return false;
        };
        let providers = AppServices::global(cx).providers.clone();
        panel_flavor(profile, providers.as_ref()) == PanelFlavor::Sql
    }

    /// Whether `connection_id` names a MongoDB connection whose provider is registered.
    fn has_registered_document_provider(&self, connection_id: Uuid, cx: &App) -> bool {
        let Some(profile) = self.profiles.read(cx).profile(connection_id) else {
            return false;
        };
        let providers = AppServices::global(cx).providers.clone();
        panel_flavor(profile, providers.as_ref()) == PanelFlavor::Document
    }

    /// Opens a dedicated MongoDB collection tab, or focuses the existing one.
    fn open_mongo_collection(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        table: TableRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let database = database.or_else(|| profile.database.clone());
        let key = mongo_key(connection_id, database.as_deref(), Some(&table.name));
        if let Some(tab) = self.mongo_panels.get(&key) {
            let panel_id = tab.panel_id();
            if self.dock_area.read(cx).panel(panel_id).is_some() {
                self.select_dock_panel(panel_id, window, cx);
                return;
            }
            self.mongo_panels.remove(&key);
        }
        let Some(database) = database else {
            return;
        };
        let collection_type = collection_type_from_kind(&table.kind);
        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let panel = cx.new(|cx| {
            MongoPanel::for_collection(
                profile,
                profiles,
                connections,
                database,
                table.name.clone(),
                collection_type,
                window,
                cx,
            )
        });
        let open = OpenPanel::Mongo(panel);
        let panel_view = self.build_domain_tab(connection_id, open, window, cx);
        self.add_center_panel(panel_view, window, cx);
    }

    fn on_explorer_event(
        &mut self,
        event: ExplorerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ExplorerEvent::Selected(id) => {
                // Selection alone never forces a tab open; only its title bar follows it.
                self.profiles
                    .update(cx, |model, cx| model.select(Some(id), cx));
            }
            ExplorerEvent::OpenConsole {
                connection_id,
                database,
            } => {
                if self.has_registered_sql_provider(connection_id, cx) {
                    let switch_database = database.is_some();
                    let _ = self.reuse_or_open_console(
                        connection_id,
                        database,
                        switch_database,
                        window,
                        cx,
                    );
                } else {
                    self.open_connection(connection_id, window, cx);
                    if let Some(database) = database {
                        self.with_sql_panel(connection_id, cx, |panel, cx| {
                            panel.set_active_database(Some(database), cx);
                        });
                    }
                }
            }
            ExplorerEvent::NewConsole {
                connection_id,
                database,
            } => {
                self.new_console(connection_id, database, window, cx);
            }
            ExplorerEvent::NewDataSource(kind) => {
                // Close the dropdown menu before opening the dialog so its focus restoration
                // cannot steal focus back from the new dialog.
                cx.defer_in(window, move |this, window, cx| {
                    this.open_new_connection_dialog(kind, window, cx);
                });
            }
            ExplorerEvent::ImportFromDbeaver => {
                cx.defer_in(window, move |this, window, cx| {
                    this.open_dbeaver_import_dialog(window, cx);
                });
            }
            ExplorerEvent::ImportFromDataGrip => {
                cx.defer_in(window, move |this, window, cx| {
                    this.open_datagrip_import_dialog(window, cx);
                });
            }
            ExplorerEvent::OpenTable {
                connection_id,
                database,
                table,
            } => {
                if self.has_registered_sql_provider(connection_id, cx) {
                    self.open_table_console(connection_id, database, table, window, cx);
                } else if self.has_registered_document_provider(connection_id, cx) {
                    self.open_mongo_collection(connection_id, database, table, window, cx);
                } else {
                    self.open_connection(connection_id, window, cx);
                }
            }
            ExplorerEvent::ShowDiagram {
                connection_id,
                database,
                scope,
            } => {
                self.open_diagram(connection_id, database, scope, window, cx);
            }
            ExplorerEvent::InsertText {
                connection_id,
                text,
            } => {
                if self.has_registered_sql_provider(connection_id, cx) {
                    if let Some(panel) =
                        self.reuse_or_open_console(connection_id, None, false, window, cx)
                    {
                        panel.update(cx, |panel, cx| {
                            panel.insert_text(&text, window, cx);
                        });
                    }
                } else {
                    self.open_connection(connection_id, window, cx);
                }
            }
            ExplorerEvent::ShowRoutineDefinition {
                connection_id,
                database,
                routine,
            } => {
                let provider = {
                    let manager = self.connections.read(cx);
                    manager.sql_for_database(connection_id, database.as_deref())
                };
                let Some(provider) = provider else {
                    if let Some(panel) = self.open_new_console(connection_id, database, window, cx)
                    {
                        panel.update(cx, |panel, cx| {
                            panel.set_editor_text(
                                "-- Failed to load routine definition:\n\
                                 -- No active connection for this database.",
                                window,
                                cx,
                            );
                        });
                    }
                    return;
                };
                let task = runtime::spawn_io(cx, async move {
                    provider.get_routine_definition(&routine).await
                });
                cx.spawn_in(window, async move |this, cx| {
                    let result = task.await;
                    let text = match result {
                        Ok(sql) => sql,
                        Err(err) => routine_definition_error_comment(&err.to_string()),
                    };
                    let _ = this.update_in(cx, |this, window, cx| {
                        let Some(panel) =
                            this.open_new_console(connection_id, database, window, cx)
                        else {
                            return;
                        };
                        panel.update(cx, |panel, cx| panel.set_editor_text(text, window, cx));
                    });
                })
                .detach();
            }
            ExplorerEvent::Edit(id) => {
                let profile = self.profiles.read(cx).profile(id).cloned();
                if let Some(profile) = profile {
                    self.open_edit_connection_dialog(profile, window, cx);
                }
            }
            ExplorerEvent::ConfigureDatabases(id) => {
                if self.profiles.read(cx).profile(id).is_some() {
                    dialogs::open_database_picker_dialog(
                        id,
                        self.profiles.clone(),
                        self.connections.clone(),
                        window,
                        cx,
                    );
                }
            }
            ExplorerEvent::Delete(id) => {
                let profile = self.profiles.read(cx).profile(id).cloned();
                if let Some(profile) = profile {
                    self.confirm_delete(profile, window, cx);
                }
            }
            ExplorerEvent::OpenLogs {
                connection_id,
                target,
                title,
            } => {
                self.open_logs(connection_id, target, title, true, window, cx);
            }
            ExplorerEvent::InspectResource {
                connection_id,
                reference,
            } => {
                self.on_inspect_resource(connection_id, reference, window, cx);
            }
            ExplorerEvent::OpenTerminal {
                connection_id,
                namespace,
                external,
            } => {
                self.request_terminal_launch(
                    connection_id,
                    namespace,
                    if external {
                        TerminalAction::External
                    } else {
                        TerminalAction::Embedded
                    },
                    window,
                    cx,
                );
            }
            ExplorerEvent::OpenRole {
                connection_id,
                role,
            } => {
                cx.defer_in(window, move |this, window, cx| {
                    dialogs::open_role_dialog(
                        connection_id,
                        role.clone(),
                        this.profiles.clone(),
                        this.connections.clone(),
                        window,
                        cx,
                    );
                });
            }
            ExplorerEvent::InspectPrincipal {
                connection_id,
                database,
                kind,
                principal,
            } => {
                cx.defer_in(window, move |this, window, cx| {
                    dialogs::open_principal_dialog(
                        connection_id,
                        database.clone(),
                        kind,
                        principal.clone(),
                        this.connections.clone(),
                        window,
                        cx,
                    );
                });
            }
        }
    }

    /// Opens or focuses the panel that owns the inspected resource.
    ///
    /// Kubernetes and unknown kinds keep the generic resource viewer; Redis databases, RabbitMQ
    /// virtual hosts, MinIO buckets and Jenkins jobs focus the matching domain panel instead.
    fn on_inspect_resource(
        &mut self,
        connection_id: Uuid,
        reference: ResourceRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let providers = AppServices::global(cx).providers.clone();
        let flavor = panel_flavor(&profile, providers.as_ref());

        match route_resource(flavor, &reference) {
            ResourceRoute::KvDatabase(index) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::Kv(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_database(index, window, cx));
                }
            }
            ResourceRoute::QueueVHost(vhost) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::Queue(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_vhost(vhost, window, cx));
                }
            }
            ResourceRoute::Bucket(bucket) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::Bucket(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_bucket(bucket, window, cx));
                }
            }
            ResourceRoute::CiCdJob(job) => {
                self.open_connection(connection_id, window, cx);
                if let Some(tab) = self.connection_panels.get(&connection_id)
                    && let OpenPanel::CiCd(panel) = &tab.panel
                {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.focus_job(job, window, cx));
                }
            }
            ResourceRoute::Resource => {
                self.open_resource(connection_id, reference, true, window, cx);
            }
        }
    }

    fn open_new_connection_dialog(
        &mut self,
        kind: ServiceKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        dialogs::open_new_connection_dialog(kind, self.profiles.clone(), window, cx);
    }

    fn open_edit_connection_dialog(
        &mut self,
        profile: ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        dialogs::open_edit_connection_dialog(profile, self.profiles.clone(), window, cx);
    }

    fn open_service_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dbeaver_workspace = cx.entity();
        let datagrip_workspace = cx.entity();
        dialogs::open_service_picker_dialog_with_imports(
            self.profiles.clone(),
            Some(Rc::new(move |window, cx| {
                let workspace = dbeaver_workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.open_dbeaver_import_dialog(window, cx);
                });
            })),
            Some(Rc::new(move |window, cx| {
                let workspace = datagrip_workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.open_datagrip_import_dialog(window, cx);
                });
            })),
            window,
            cx,
        );
    }

    /// Opens the DBeaver import dialog for the current Kestrel profiles.
    pub fn open_dbeaver_import_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let existing_profiles = self.profiles.read(cx).profiles.clone();
        let workspace = cx.entity();
        dialogs::open_dbeaver_import_dialog(
            existing_profiles,
            move |entries, _window, cx| {
                let workspace = workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.import_connections(entries, cx);
                });
            },
            window,
            cx,
        );
    }

    /// Opens the DataGrip import dialog for the current Kestrel profiles.
    pub fn open_datagrip_import_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let existing_profiles = self.profiles.read(cx).profiles.clone();
        let workspace = cx.entity();
        dialogs::open_datagrip_import_dialog(
            existing_profiles,
            move |entries, _window, cx| {
                let workspace = workspace.clone();
                workspace.update(cx, |this, cx| {
                    this.import_connections_from(entries, "DataGrip", cx);
                });
            },
            window,
            cx,
        );
    }

    /// Persists imported profiles and their non-empty secrets, then refreshes the profile list.
    ///
    /// Secrets go through the profile service's secret store keyed by profile id; plaintext
    /// passwords are never written into the profile document. Each entry is validated and saved
    /// independently so one invalid connection cannot roll back or hide the others.
    pub fn import_connections(
        &mut self,
        entries: Vec<(ConnectionProfile, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        self.import_connections_from(entries, "DBeaver", cx);
    }

    /// Persists imported profiles and reports `source_label` in the status message.
    pub fn import_connections_from(
        &mut self,
        entries: Vec<(ConnectionProfile, Option<String>)>,
        source_label: &'static str,
        cx: &mut Context<Self>,
    ) {
        if entries.is_empty() {
            return;
        }
        let services = AppServices::global(cx);
        let service = services.profile_service();
        let task = runtime::spawn_blocking_io(cx, move || -> CoreResult<(usize, Vec<String>)> {
            let mut imported_count = 0usize;
            let mut failures = Vec::new();
            for (profile, secret) in entries {
                let label = profile.name.clone();
                match service.save(profile, secret.filter(|secret| !secret.is_empty())) {
                    Ok(()) => imported_count += 1,
                    Err(error) => failures.push(format!("{label}: {error}")),
                }
            }
            Ok((imported_count, failures))
        });

        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let (imported_count, failures) = match result {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        this.profiles.update(cx, |model, cx| {
                            model.set_status(
                                StatusMessage::error(format!(
                                    "{source_label} import failed: {error}"
                                )),
                                cx,
                            );
                        });
                        cx.notify();
                        return;
                    }
                };
                if imported_count > 0 {
                    let message = if failures.is_empty() {
                        format!("Imported {imported_count} connections from {source_label}")
                    } else {
                        format!(
                            "Imported {imported_count} from {source_label} ({} failed: {})",
                            failures.len(),
                            failures.join("; ")
                        )
                    };
                    this.profiles.update(cx, |model, cx| {
                        model.set_status(
                            if failures.is_empty() {
                                StatusMessage::success(message)
                            } else {
                                StatusMessage::error(message)
                            },
                            cx,
                        );
                        model.reload(cx);
                    });
                    cx.notify();
                } else if !failures.is_empty() {
                    let message = format!(
                        "{source_label} import failed ({} failed: {})",
                        failures.len(),
                        failures.join("; ")
                    );
                    this.profiles.update(cx, |model, cx| {
                        model.set_status(StatusMessage::error(message), cx);
                    });
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open_ai_settings_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        dialogs::open_ai_settings_dialog(window, cx);
    }

    /// Registers a SQL console and wires its events for both live opening and session restore.
    fn build_console(
        &mut self,
        panel: Entity<SqlPanel>,
        connection_id: Uuid,
        ordinal: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Arc<dyn BasePanelView> {
        let console_key = panel.entity_id();
        let panel_id = PanelId::from(console_key);
        let subscription = cx.subscribe_in(
            &panel,
            window,
            move |this, _panel, event: &SqlPanelEvent, window, cx| match event {
                SqlPanelEvent::Closed(_) => {
                    if this.consoles.remove(console_key).is_some() {
                        cx.notify();
                    }
                }
                SqlPanelEvent::Activated => this.consoles.touch(console_key),
                SqlPanelEvent::ResultsRequested => this.on_center_panel_used(panel_id, cx),
                SqlPanelEvent::TitleChanged => {
                    this.dock_area.update(cx, |_, cx| cx.notify());
                }
                SqlPanelEvent::SessionChanged => {
                    this.mark_session_dirty(cx);
                    if this.center_tabs(None, cx).1 == Some(panel_id) {
                        this.sync_copilot_context(cx);
                    }
                }
                SqlPanelEvent::OpenCopilot { focus, prompt } => {
                    this.open_copilot_for_focus(focus.clone(), prompt.clone(), window, cx);
                }
                SqlPanelEvent::ToggleResultOrientation => {
                    this.toggle_sql_result_orientation(cx);
                }
            },
        );

        panel.update(cx, |panel, cx| panel.set_console_ordinal(ordinal, cx));
        let orientation = self.sql_result_orientation;
        panel.update(cx, |panel, cx| {
            panel.set_external_result_pane(true);
            panel.set_result_orientation(orientation, cx);
        });
        let result_view = cx.new(|cx| SqlResultIslandView::new(panel.clone(), cx));
        let panel_view = panel_handle(panel.clone());
        self.consoles.insert(
            console_key,
            connection_id,
            ordinal,
            ConsoleTab {
                panel,
                panel_id,
                result_view,
                _subscription: subscription,
            },
        );
        panel_view
    }

    /// Registers a domain or summary panel and wires its events for live opening and restore.
    fn build_domain_tab(
        &mut self,
        connection_id: Uuid,
        open: OpenPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Arc<dyn BasePanelView> {
        let subscription = match &open {
            OpenPanel::Generic(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &ConnectionPanelEvent, window, cx| {
                    let ConnectionPanelEvent::Closed(id) = event;
                    this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                },
            ),
            OpenPanel::Kv(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &KvPanelEvent, window, cx| match event {
                    KvPanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    KvPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Queue(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &QueuePanelEvent, window, cx| match event {
                    QueuePanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    QueuePanelEvent::OpenCopilot { focus, prompt } => {
                        this.open_copilot_for_focus(
                            focus.clone(),
                            Some(prompt.clone()),
                            window,
                            cx,
                        );
                    }
                    QueuePanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Bucket(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &BucketPanelEvent, window, cx| match event {
                    BucketPanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    BucketPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::CiCd(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &CiCdPanelEvent, window, cx| match event {
                    CiCdPanelEvent::Closed(id) => {
                        this.forget_closed_panel(*id, panel.entity_id(), window, cx);
                    }
                    CiCdPanelEvent::OpenCopilot { focus, prompt } => {
                        this.open_copilot_for_focus(
                            focus.clone(),
                            Some(prompt.clone()),
                            window,
                            cx,
                        );
                    }
                    CiCdPanelEvent::OpenLogs {
                        connection_id,
                        target,
                        title,
                    } => {
                        this.open_logs(
                            *connection_id,
                            target.clone(),
                            title.clone(),
                            true,
                            window,
                            cx,
                        );
                    }
                    CiCdPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Mongo(panel) => cx.subscribe_in(
                panel,
                window,
                |this, panel, event: &MongoPanelEvent, _window, cx| match event {
                    MongoPanelEvent::Closed(_) => {
                        this.mongo_panels
                            .retain(|_, tab| tab.panel.entity_id() != panel.entity_id());
                        cx.notify();
                    }
                    MongoPanelEvent::SessionChanged => {
                        let panel_id = PanelId::from(panel.entity_id());
                        this.mark_session_dirty(cx);
                        if this.center_tabs(None, cx).1 == Some(panel_id) {
                            this.sync_copilot_context(cx);
                        }
                    }
                },
            ),
            OpenPanel::Log(_)
            | OpenPanel::Resource(_)
            | OpenPanel::Diagram(_)
            | OpenPanel::Terminal(_) => {
                unreachable!("auxiliary viewers are not domain connection tabs")
            }
        };

        let tab = OpenTab {
            panel: open,
            _subscription: Some(subscription),
        };
        let key = match &tab.panel {
            OpenPanel::Mongo(panel) => Some(mongo_key(
                connection_id,
                panel.read(cx).database(),
                panel.read(cx).collection(),
            )),
            _ => None,
        };
        let panel_view = tab.panel.panel_view();
        if let Some(key) = key {
            self.mongo_panels.insert(key, tab);
        } else {
            self.connection_panels.insert(connection_id, tab);
        }
        panel_view
    }

    fn open_connection(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(profile) = self.profiles.read(cx).profile(id).cloned() else {
            return;
        };

        self.profiles
            .update(cx, |model, cx| model.select(Some(id), cx));

        if profile.kind == ServiceKind::MongoDb {
            let mut candidates: Vec<(String, PanelId, bool)> = self
                .mongo_panels
                .iter()
                .filter_map(|(key, tab)| match &tab.panel {
                    OpenPanel::Mongo(panel) if panel.read(cx).profile().id == id => Some((
                        key.clone(),
                        tab.panel_id(),
                        panel.read(cx).collection().is_none(),
                    )),
                    _ => None,
                })
                .collect();
            candidates
                .sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0)));
            if let Some((_, panel_id, _)) = candidates.into_iter().next() {
                self.select_dock_panel(panel_id, window, cx);
                return;
            }
            let profiles = self.profiles.clone();
            let connections = self.connections.clone();
            let panel = cx.new(|cx| MongoPanel::new(profile, profiles, connections, window, cx));
            let open = OpenPanel::Mongo(panel);
            let panel_view = self.build_domain_tab(id, open, window, cx);
            self.add_center_panel(panel_view, window, cx);
            return;
        }

        if let Some(tab) = self.connection_panels.get(&id) {
            let panel_id = PanelId::from(tab.panel.entity_id());
            self.select_dock_panel(panel_id, window, cx);
            return;
        }

        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let providers = AppServices::global(cx).providers.clone();

        let open = match panel_flavor(&profile, providers.as_ref()) {
            PanelFlavor::Sql => {
                let _ = self.reuse_or_open_console(id, None, false, window, cx);
                return;
            }
            PanelFlavor::Kv => {
                let panel = cx.new(|cx| KvPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Kv(panel)
            }
            PanelFlavor::Queue => {
                let panel =
                    cx.new(|cx| QueuePanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Queue(panel)
            }
            PanelFlavor::Bucket => {
                let panel =
                    cx.new(|cx| BucketPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Bucket(panel)
            }
            PanelFlavor::CiCd => {
                let panel = cx.new(|cx| CiCdPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::CiCd(panel)
            }
            PanelFlavor::Document => {
                let panel =
                    cx.new(|cx| MongoPanel::new(profile, profiles, connections, window, cx));
                OpenPanel::Mongo(panel)
            }
            PanelFlavor::Generic => {
                let panel = cx.new(|cx| ConnectionPanel::new(profile, cx));
                OpenPanel::Generic(panel)
            }
        };

        let panel_view = self.build_domain_tab(id, open, window, cx);
        self.add_center_panel(panel_view, window, cx);
    }

    /// Opens a brand-new SQL console on `connection_id`, optionally starting on `database`.
    fn new_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let _ = self.open_new_console(connection_id, database, window, cx);
    }

    /// Lowest unused positive ordinal for consoles of `connection_id` in one numbering pool.
    ///
    /// Manual consoles and table preview tabs are numbered independently so table tabs never
    /// consume `console_1`, `console_2`, … from manually created consoles.
    fn next_console_ordinal(&self, connection_id: Uuid, table_console: bool, cx: &App) -> u32 {
        self.consoles.next_ordinal_where(connection_id, |entry| {
            entry.value.panel.read(cx).table_source().is_some() == table_console
        })
    }

    fn open_new_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqlPanel>> {
        if !self.has_registered_sql_provider(connection_id, cx) {
            return None;
        }
        let profile = self.profiles.read(cx).profile(connection_id).cloned()?;
        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let ordinal = self.next_console_ordinal(connection_id, false, cx);
        let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
        let panel_view = self.build_console(panel.clone(), connection_id, ordinal, window, cx);
        if let Some(database) = database {
            panel.update(cx, |panel, cx| {
                panel.set_active_database(Some(database), cx)
            });
        }
        self.add_center_panel(panel_view, window, cx);

        let panel_for_focus = panel.clone();
        cx.defer_in(window, move |_this, window, cx| {
            panel_for_focus.update(cx, |panel, cx| panel.focus_editor(window, cx));
        });
        Some(panel)
    }

    /// Opens a dedicated SQL console tab for `table`, or focuses its existing tab.
    ///
    /// DataGrip/DBeaver style: each table preview gets its own tab titled with the table name,
    /// and double-clicking the same table again focuses that tab instead of duplicating it or
    /// overwriting another console's query.
    fn open_table_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        table: TableRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = OpenedTableSource {
            connection_id,
            database: database.clone(),
            schema: table.schema.clone(),
            name: table.name.clone(),
        };
        let existing = self
            .consoles
            .iter_connection(connection_id)
            .find(|entry| entry.value.panel.read(cx).table_source() == Some(&source))
            .map(|entry| (entry.key, entry.value.panel.clone(), entry.value.panel_id));
        if let Some((key, panel, panel_id)) = existing {
            self.consoles.touch(key);
            self.select_dock_panel(panel_id, window, cx);
            cx.defer_in(window, move |_this, window, cx| {
                panel.update(cx, |panel, cx| panel.focus_editor(window, cx));
            });
            return;
        }

        let Some(profile) = self.profiles.read(cx).profile(connection_id).cloned() else {
            return;
        };
        let profiles = self.profiles.clone();
        let connections = self.connections.clone();
        let ordinal = self.next_console_ordinal(connection_id, true, cx);
        let panel = cx.new(|cx| SqlPanel::new(profile, profiles, connections, window, cx));
        panel.update(cx, |panel, cx| {
            panel.set_table_source(Some(source), cx);
        });
        let panel_view = self.build_console(panel.clone(), connection_id, ordinal, window, cx);
        self.add_center_panel(panel_view, window, cx);
        panel.update(cx, |panel, cx| {
            panel.preview_table(&table, database, window, cx);
        });

        let panel_for_focus = panel.clone();
        cx.defer_in(window, move |_this, window, cx| {
            panel_for_focus.update(cx, |panel, cx| panel.focus_editor(window, cx));
        });
    }

    /// Focuses the most recent SQL console of `connection_id`, or opens `console_1` when none
    /// is open.
    fn reuse_or_open_console(
        &mut self,
        connection_id: Uuid,
        database: Option<String>,
        switch_database: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqlPanel>> {
        if let Some((key, panel, panel_id)) = self
            .consoles
            .most_recent(connection_id)
            .map(|entry| (entry.key, entry.value.panel.clone(), entry.value.panel_id))
        {
            self.consoles.touch(key);
            self.select_dock_panel(panel_id, window, cx);
            if switch_database {
                let differs = panel.read(cx).active_database().map(str::to_string) != database;
                if differs {
                    panel.update(cx, |panel, cx| panel.set_active_database(database, cx));
                    self.dock_area.update(cx, |_, cx| cx.notify());
                }
            }
            cx.defer_in(window, move |_this, window, cx| {
                panel.update(cx, |panel, cx| panel.focus_editor(window, cx));
            });
            return self
                .consoles
                .most_recent(connection_id)
                .map(|entry| entry.value.panel.clone());
        }

        self.new_console(connection_id, database, window, cx);
        self.consoles
            .most_recent(connection_id)
            .map(|entry| entry.value.panel.clone())
    }

    /// Runs `update` against the most recently used SQL console of `id` when one is open.
    fn with_sql_panel(
        &mut self,
        id: Uuid,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut SqlPanel, &mut Context<SqlPanel>),
    ) {
        let Some(panel) = self
            .consoles
            .most_recent(id)
            .map(|entry| entry.value.panel.clone())
        else {
            return;
        };
        panel.update(cx, update);
    }

    /// Drops a closed panel from the map, unless a newer panel reused the connection id.
    fn forget_closed_panel(
        &mut self,
        id: Uuid,
        entity_id: EntityId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let matches = self
            .connection_panels
            .get(&id)
            .is_some_and(|tab| tab.panel.entity_id() == entity_id);
        if matches {
            // Dropping the tab also drops its subscription, so the panel is left unobserved.
            self.connection_panels.remove(&id);
        }
        cx.notify();
    }

    /// Closes the tab of `id` and removes it from the dock.
    fn close_panel(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.connection_panels.remove(&id) else {
            return;
        };
        // The tab is already unlinked from the map, so a `Closed` event raised while the panel
        // is removed finds no entry; the subscription drops together with the tab.
        match tab.panel {
            OpenPanel::Generic(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Kv(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Queue(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Bucket(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::CiCd(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Log(panel) => {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Resource(panel) => {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Diagram(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Mongo(panel) => {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
            OpenPanel::Terminal(panel) => {
                panel.update(cx, |panel, cx| panel.shutdown(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
    }

    /// Closes every SQL console of `id`, marking each panel as pointing at a missing profile.
    fn close_consoles(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let removed = self.consoles.remove_connection(id);
        for entry in removed {
            let panel = entry.value.panel;
            panel.update(cx, |panel, cx| panel.mark_missing(cx));
            self.dock_area
                .update(cx, |area, cx| area.remove_panel(panel, window, cx));
        }
    }

    /// Closes one dock tab and forgets its owner in the matching registry.
    ///
    /// Removing the registry entry before the dock panel means the panel's removal callback
    /// cannot release a lease or drop an entry twice. Closing a console only drops its lease;
    /// the shared [`ConnectionManager`] session stays open for the explorer and other consoles.
    fn close_tab(&mut self, panel_id: PanelId, window: &mut Window, cx: &mut Context<Self>) {
        let console_key = self
            .consoles
            .iter()
            .find(|entry| PanelId::from(entry.key) == panel_id)
            .map(|entry| entry.key);
        let connection_id = self
            .connection_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(id, _)| *id);
        let log_key = self
            .log_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());
        let resource_key = self
            .resource_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());
        let diagram_key = self
            .diagram_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());
        let mongo_key_value = self
            .mongo_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| key.clone());
        let terminal_key = self
            .terminal_panels
            .iter()
            .find(|(_, tab)| tab.panel_id() == panel_id)
            .map(|(key, _)| *key);

        if let Some(saved) = self.saved_tab(panel_id, cx) {
            if self.closed_tabs.len() == MAX_CLOSED_TABS {
                self.closed_tabs.remove(0);
            }
            self.closed_tabs.push(saved);
        }

        if let Some(key) = console_key {
            if let Some(entry) = self.consoles.remove(key) {
                let panel = entry.value.panel;
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(id) = connection_id {
            if let Some(tab) = self.connection_panels.remove(&id) {
                match tab.panel {
                    OpenPanel::Generic(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Kv(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Queue(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Bucket(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::CiCd(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Log(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Resource(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Diagram(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Mongo(panel) => {
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                    OpenPanel::Terminal(panel) => {
                        panel.update(cx, |panel, cx| panel.shutdown(cx));
                        self.dock_area
                            .update(cx, |area, cx| area.remove_panel(panel, window, cx));
                    }
                }
            }
        } else if let Some(key) = mongo_key_value {
            if let Some(tab) = self.mongo_panels.remove(&key)
                && let OpenPanel::Mongo(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(key) = log_key {
            if let Some(tab) = self.log_panels.remove(&key)
                && let OpenPanel::Log(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(key) = resource_key {
            if let Some(tab) = self.resource_panels.remove(&key)
                && let OpenPanel::Resource(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(key) = diagram_key {
            if let Some(tab) = self.diagram_panels.remove(&key)
                && let OpenPanel::Diagram(panel) = tab.panel
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else if let Some(key) = terminal_key {
            if let Some(tab) = self.terminal_panels.remove(&key)
                && let OpenPanel::Terminal(panel) = tab.panel
            {
                panel.update(cx, |panel, cx| panel.shutdown(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        } else {
            return;
        }

        if self.dock_area.read(cx).is_empty(DockPlacement::Center, cx) {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Closes the active center tab, asking first while it runs a shell.
    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel_id) = self.center_tabs(Some(window), cx).1 else {
            return;
        };
        let runs_shell = self.terminal_panels.values().any(|tab| {
            tab.panel_id() == panel_id
                && matches!(&tab.panel, OpenPanel::Terminal(panel) if matches!(
                    panel.read(cx).state(),
                    K8sTerminalState::Starting | K8sTerminalState::Running
                ))
        });
        if !runs_shell {
            self.close_tab_and_focus_next(panel_id, window, cx);
            return;
        }
        if window.has_active_dialog(cx) {
            return;
        }
        let workspace = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let workspace = workspace.clone();
            alert
                .confirm()
                .title("Close terminal")
                .description("The shell is still running. Closing the tab ends it.")
                .ok_text("Close")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let workspace = workspace.clone();
                    // The dialog has to let go of the focus before the next tab can take it.
                    window.defer(cx, move |window, cx| {
                        let _ = workspace.update(cx, |this, cx| {
                            let open = |tab: &OpenTab| tab.panel_id() == panel_id;
                            if this.terminal_panels.values().any(open) {
                                this.close_tab_and_focus_next(panel_id, window, cx);
                            }
                        });
                    });
                    true
                })
        });
    }

    /// Closes a center tab and focuses the next one, so the shortcut can be repeated.
    fn close_tab_and_focus_next(
        &mut self,
        panel_id: PanelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let group = panel_group(self.dock_area.read(cx), panel_id);
        self.close_tab(panel_id, window, cx);
        // Stay in the same split group; the dock moves focus itself when that was its last tab.
        let next = group
            .and_then(|group| active_panel_in_group(self.dock_area.read(cx), group))
            .or_else(|| self.center_tabs(Some(window), cx).1);
        if let Some(next) = next {
            // The closed tab may have had the focus while another group was in use.
            self.on_center_panel_used(next, cx);
            self.focus_center_tab(next, window, cx);
        }
    }

    /// Selects a center tab by position, counting across split groups from left to right.
    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (tabs, _) = self.center_tabs(None, cx);
        let panel_id = if index + 1 == shortcuts::SELECT_TAB.len() {
            tabs.last()
        } else {
            tabs.get(index)
        };
        if let Some(panel_id) = panel_id.copied() {
            self.select_dock_panel(panel_id, window, cx);
            self.focus_center_tab(panel_id, window, cx);
        }
    }

    /// Moves keyboard focus into a center tab: the editor of a SQL console, else the panel.
    fn focus_center_tab(&self, panel_id: PanelId, window: &mut Window, cx: &mut Context<Self>) {
        let console = self
            .consoles
            .iter()
            .find(|entry| entry.value.panel_id == panel_id)
            .map(|entry| entry.value.panel.clone());
        let panel = self
            .dock_area
            .read(cx)
            .panel(panel_id)
            .map(|panel| panel.focus_handle(cx));
        if let Some(panel) = panel {
            panel.focus(window, cx);
        }
        if let Some(console) = console {
            cx.defer_in(window, move |_this, window, cx| {
                console.update(cx, |panel, cx| panel.focus_editor(window, cx));
            });
        }
    }

    /// Reopens the most recently closed tab, skipping tabs that are open again or whose
    /// connection is gone. A reopened console keeps its text but never runs it.
    fn reopen_closed_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        while let Some(tab) = self.closed_tabs.pop() {
            let already_open = match &tab {
                SavedTab::Sql {
                    connection_id,
                    table_source: Some(source),
                    ..
                } => self
                    .consoles
                    .iter_connection(*connection_id)
                    .any(|entry| entry.value.panel.read(cx).table_source() == Some(source)),
                _ => self.owns_connection_tab(&tab),
            };
            let Some(profile) = self
                .profiles
                .read(cx)
                .profile(tab.connection_id())
                .filter(|profile| {
                    tab.flavor() == panel_flavor(profile, &AppServices::global(cx).providers)
                })
                .cloned()
            else {
                continue;
            };
            if already_open {
                continue;
            }

            let (panel_id, view) = self.build_saved_tab(profile, tab, window, cx);
            self.add_center_panel(view, window, cx);
            self.focus_center_tab(panel_id, window, cx);
            self.mark_session_dirty(cx);
            cx.notify();
            return;
        }
    }

    /// Closes the terminal, log, resource and diagram tabs of a deleted profile.
    fn close_connection_extras(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        let terminal_keys: Vec<EntityId> = self
            .terminal_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Terminal(panel) if panel.read(cx).profile().id == id)
            })
            .map(|(key, _)| *key)
            .collect();
        for key in terminal_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Terminal(panel),
                ..
            }) = self.terminal_panels.remove(&key)
            {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }

        let log_keys: Vec<String> = self
            .log_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Log(panel) if panel.read(cx).connection_id() == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in log_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Log(panel),
                ..
            }) = self.log_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }

        let resource_keys: Vec<String> = self
            .resource_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Resource(panel) if panel.read(cx).connection_id() == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in resource_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Resource(panel),
                ..
            }) = self.resource_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }

        let mongo_keys: Vec<String> = self
            .mongo_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Mongo(panel) if panel.read(cx).profile().id == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in mongo_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Mongo(panel),
                ..
            }) = self.mongo_panels.remove(&key)
            {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }

        let mut diagram_keys: Vec<String> = self
            .diagram_panels
            .iter()
            .filter(|(_, tab)| {
                matches!(&tab.panel, OpenPanel::Diagram(panel) if panel.read(cx).profile().id == id)
            })
            .map(|(key, _)| key.clone())
            .collect();
        diagram_keys.sort();
        for key in diagram_keys {
            if let Some(OpenTab {
                panel: OpenPanel::Diagram(panel),
                ..
            }) = self.diagram_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
    }

    fn sync_connection_panels(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let profiles = self.profiles.read(cx).profiles.clone();
        let providers = AppServices::global(cx).providers.clone();
        let current: HashMap<Uuid, ConnectionProfile> = profiles
            .iter()
            .map(|profile| (profile.id, profile.clone()))
            .collect();

        // Deleted profiles: drop the session and every tab it owned. The explorer also observes
        // the profile list, so its rows and expanded state disappear on their own.
        let removed: Vec<Uuid> = self
            .known_profiles
            .keys()
            .filter(|id| !current.contains_key(*id))
            .copied()
            .collect();
        for id in removed {
            self.connections
                .update(cx, |manager, cx| manager.remove_profile(id, cx));
            self.close_consoles(id, window, cx);
            self.close_panel(id, window, cx);
            self.close_connection_extras(id, window, cx);
        }

        // Edited profiles: reconnect active sessions with the new endpoint.
        for (id, profile) in &current {
            if self
                .known_profiles
                .get(id)
                .is_some_and(|known| connection_parameters_changed(known, profile))
            {
                self.connections.update(cx, |manager, cx| {
                    manager.invalidate_profile(*id, true, cx);
                });
            }
        }

        let mut updates = Vec::new();
        let mut close = Vec::new();

        for (id, tab) in &self.connection_panels {
            match current.get(id) {
                Some(profile) => {
                    let opens_expected = tab
                        .panel
                        .flavor()
                        .is_some_and(|flavor| flavor == panel_flavor(profile, providers.as_ref()));
                    if !opens_expected {
                        // The service kind moved between panels (or lost its provider); the old
                        // tab cannot represent the edited profile any more.
                        close.push(*id);
                    } else {
                        updates.push((*id, profile.clone()));
                    }
                }
                None => close.push(*id),
            }
        }

        for (id, profile) in updates {
            let Some(tab) = self.connection_panels.get(&id) else {
                continue;
            };
            match &tab.panel {
                OpenPanel::Generic(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Kv(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Queue(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Bucket(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::CiCd(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Mongo(panel) => {
                    let panel = panel.clone();
                    panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
                }
                OpenPanel::Log(_)
                | OpenPanel::Resource(_)
                | OpenPanel::Diagram(_)
                | OpenPanel::Terminal(_) => {}
            }
        }

        for id in close {
            self.close_panel(id, window, cx);
        }

        // MongoDB collection tabs are tracked in `mongo_panels`; keep every open collection on
        // a valid Document connection and drop tabs whose connection vanished or changed kind.
        let mut mongo_updates: Vec<(Entity<MongoPanel>, ConnectionProfile)> = Vec::new();
        let mut mongo_close: Vec<String> = Vec::new();
        for (key, tab) in &self.mongo_panels {
            let OpenPanel::Mongo(panel) = &tab.panel else {
                continue;
            };
            let id = panel.read(cx).profile().id;
            match current.get(&id) {
                Some(profile)
                    if panel_flavor(profile, providers.as_ref()) == PanelFlavor::Document =>
                {
                    mongo_updates.push((panel.clone(), profile.clone()));
                }
                _ => mongo_close.push(key.clone()),
            }
        }
        mongo_close.sort();
        for key in mongo_close {
            if let Some(OpenTab {
                panel: OpenPanel::Mongo(panel),
                ..
            }) = self.mongo_panels.remove(&key)
            {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
        for (panel, profile) in mongo_updates {
            panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
        }

        // Diagram tabs stay open across color/name edits, but drop when their profile vanishes
        // or no longer belongs to a SQL provider.
        let mut diagram_updates: Vec<(Entity<DiagramPanel>, ConnectionProfile, bool)> = Vec::new();
        let mut diagram_close: Vec<String> = Vec::new();
        for (key, tab) in &self.diagram_panels {
            let OpenPanel::Diagram(panel) = &tab.panel else {
                continue;
            };
            let id = panel.read(cx).profile().id;
            match current.get(&id) {
                Some(profile) if panel_flavor(profile, providers.as_ref()) == PanelFlavor::Sql => {
                    let params_changed = self
                        .known_profiles
                        .get(&id)
                        .is_some_and(|known| connection_parameters_changed(known, profile));
                    diagram_updates.push((panel.clone(), profile.clone(), params_changed));
                }
                _ => diagram_close.push(key.clone()),
            }
        }
        diagram_close.sort();
        for key in diagram_close {
            if let Some(OpenTab {
                panel: OpenPanel::Diagram(panel),
                ..
            }) = self.diagram_panels.remove(&key)
            {
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
        for (panel, profile, params_changed) in diagram_updates {
            panel.update(cx, |panel, cx| {
                panel.set_profile(profile, cx);
                if params_changed {
                    panel.refresh(cx);
                }
            });
        }

        // SQL consoles are tracked outside `connection_panels`; sync every console of each
        // connection and drop those whose profile vanished or no longer opens a SQL panel.
        let mut console_connections: HashMap<Uuid, Vec<Entity<SqlPanel>>> = HashMap::new();
        for entry in self.consoles.iter() {
            console_connections
                .entry(entry.connection_id)
                .or_default()
                .push(entry.value.panel.clone());
        }
        for (id, panels) in console_connections {
            let Some(profile) = current.get(&id) else {
                self.close_consoles(id, window, cx);
                continue;
            };
            if panel_flavor(profile, providers.as_ref()) != PanelFlavor::Sql {
                self.close_consoles(id, window, cx);
                continue;
            }

            let params_changed = self
                .known_profiles
                .get(&id)
                .is_some_and(|known| connection_parameters_changed(known, profile));
            for panel in panels {
                let needs_connect = panel.read(cx).needs_connect();
                panel.update(cx, |panel, cx| {
                    panel.set_profile(profile.clone(), cx);
                    if params_changed && !needs_connect {
                        let database = panel.active_database().map(str::to_string);
                        panel.set_active_database(database, cx);
                    }
                });
            }
            if params_changed {
                self.dock_area.update(cx, |_, cx| cx.notify());
            }
        }

        // Embedded terminals stay open across color/name edits, but stop their shell immediately
        // when the profile is deleted, becomes read-only, changes kind or changes endpoint.
        let mut terminal_updates: Vec<(Entity<K8sTerminalPanel>, ConnectionProfile)> = Vec::new();
        let mut terminal_close: Vec<EntityId> = Vec::new();
        for (key, tab) in &self.terminal_panels {
            let OpenPanel::Terminal(panel) = &tab.panel else {
                continue;
            };
            let id = panel.read(cx).profile().id;
            match current.get(&id) {
                Some(profile) if profile.kind == ServiceKind::Kubernetes => {
                    terminal_updates.push((panel.clone(), profile.clone()));
                }
                _ => terminal_close.push(*key),
            }
        }
        for key in terminal_close {
            if let Some(OpenTab {
                panel: OpenPanel::Terminal(panel),
                ..
            }) = self.terminal_panels.remove(&key)
            {
                panel.update(cx, |panel, cx| panel.mark_missing(cx));
                self.dock_area
                    .update(cx, |area, cx| area.remove_panel(panel, window, cx));
            }
        }
        for (panel, profile) in terminal_updates {
            panel.update(cx, |panel, cx| panel.set_profile(profile, cx));
        }

        // Log and resource viewers only need the color tag and service kind, not the full profile.
        for tab in self.log_panels.values() {
            if let OpenPanel::Log(panel) = &tab.panel {
                let id = panel.read(cx).connection_id();
                let profile = current.get(&id);
                let color = profile.and_then(|profile| profile.color);
                let kind = profile.map(|profile| profile.kind);
                panel.update(cx, |panel, cx| {
                    panel.set_connection_color(color, cx);
                    panel.set_profile_kind(kind, cx);
                });
            }
        }
        for tab in self.resource_panels.values() {
            if let OpenPanel::Resource(panel) = &tab.panel {
                let color = current
                    .get(&panel.read(cx).connection_id())
                    .and_then(|profile| profile.color);
                panel.update(cx, |panel, cx| panel.set_connection_color(color, cx));
            }
        }

        // Panel entities repaint themselves, but the dock's tab bar reads their titles from the
        // area, so it needs a nudge to redraw renamed or removed connections.
        self.dock_area.update(cx, |_, cx| cx.notify());
        self.known_profiles = current;
        if self.copilot_open {
            self.sync_copilot_context(cx);
        }
    }

    fn confirm_delete(
        &mut self,
        profile: ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = profile.id;
        let name = profile.name.clone();
        let environment = profile.environment;
        let profiles = self.profiles.clone();

        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let profiles = profiles.clone();
            alert
                .confirm()
                .title("Delete connection")
                .description(format!(
                    "Delete \"{name}\" ({})? Its stored secret is removed as well.",
                    env_style::display_name(environment)
                ))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _window, cx| {
                    profiles.update(cx, |model, cx| model.delete(id, cx).detach());
                    true
                })
        });
    }

    /// Applies the staged update, asking for confirmation while connections are live.
    fn request_update_restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(install) = self.update_model.read(cx).pending_install_mode() else {
            return;
        };
        if !self.connections.read(cx).has_live_sessions() {
            self.update_model
                .update(cx, |model, cx| model.apply_update(window, cx));
            return;
        }
        self.open_update_restart_confirm_dialog(window, cx, install);
    }

    fn open_update_restart_confirm_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        install: InstallMode,
    ) {
        let (title, action_label, warning) = match install {
            InstallMode::OpenInstaller => (
                "Open Installer",
                "Open Installer",
                "Opening the installer will quit Kestrel and close active connections, open \
                 transactions, terminals, and unsaved edits.",
            ),
            InstallMode::RestartInPlace | InstallMode::BrowserOnly => (
                "Restart to Update",
                "Restart to Update",
                "Restarting Kestrel will close active connections, open transactions, terminals, \
                 and unsaved edits.",
            ),
        };
        let workspace = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let workspace = workspace.clone();
            dialog
                .title(title)
                .w(px(480.))
                .child(
                    v_flex()
                        .id("update-restart-confirm-dialog")
                        .debug_selector(|| "update-restart-confirm-dialog".to_string())
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().foreground)
                                .child(warning),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("Cancel keeps your session open."),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("update-restart-cancel")
                                .debug_selector(|| "update-restart-cancel".to_string())
                                .label("Cancel")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("update-restart-confirm")
                                .debug_selector(|| "update-restart-confirm".to_string())
                                .primary()
                                .label(action_label)
                                .on_click(move |_, window, cx| {
                                    let workspace = workspace.clone();
                                    window.close_dialog(cx);
                                    let _ = workspace.update(cx, |this, cx| {
                                        this.update_model.update(cx, |model, cx| {
                                            model.apply_update(window, cx);
                                        });
                                    });
                                }),
                        ),
                )
        });
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        self.sidebar_anim_seq = self.sidebar_anim_seq.wrapping_add(1);
        let seq = self.sidebar_anim_seq;
        if self.sidebar_collapsed {
            self.sidebar_animating_expand = false;
            self.sidebar_animating_collapse = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(SIDEBAR_TOGGLE_ANIMATION)
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.sidebar_anim_seq == seq && this.sidebar_animating_collapse {
                        this.sidebar_animating_collapse = false;
                        cx.notify();
                    }
                });
            })
            .detach();
        } else {
            self.sidebar_animating_collapse = false;
            self.sidebar_animating_expand = true;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(SIDEBAR_TOGGLE_ANIMATION)
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.sidebar_anim_seq == seq && this.sidebar_animating_expand {
                        this.sidebar_animating_expand = false;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        self.mark_session_dirty(cx);
        cx.notify();
    }

    /// Opens or closes the right-side Copilot island.
    pub fn toggle_copilot(&mut self, cx: &mut Context<Self>) {
        let open = !self.copilot_open;
        self.animate_copilot(open, cx);
    }

    /// Applies the new logical Copilot state and runs the 200ms width animation toward it.
    fn animate_copilot(&mut self, open: bool, cx: &mut Context<Self>) {
        self.start_copilot_transition(open, cx);
        if open {
            self.sync_copilot_context(cx);
        }
    }

    /// Starts the Copilot open/close transition without changing its context.
    fn start_copilot_transition(&mut self, open: bool, cx: &mut Context<Self>) {
        self.copilot_open = open;
        self.copilot_anim_seq = self.copilot_anim_seq.wrapping_add(1);
        let seq = self.copilot_anim_seq;
        self.copilot_animating = Some(if open {
            CopilotAnim::Opening
        } else {
            CopilotAnim::Closing
        });
        self.mark_session_dirty(cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(COPILOT_TOGGLE_ANIMATION)
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copilot_anim_seq == seq {
                    this.copilot_animating = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn close_copilot(&mut self, cx: &mut Context<Self>) {
        if !self.copilot_open {
            return;
        }
        self.animate_copilot(false, cx);
    }

    /// Reads the active center tab's environment, connection, database and focus for Copilot.
    fn active_copilot_context(
        &self,
        cx: &App,
    ) -> (
        Option<Environment>,
        Option<Uuid>,
        Option<String>,
        Option<AgentFocus>,
    ) {
        let active_panel = self.center_tabs(None, cx).1;
        if let Some(panel_id) = active_panel {
            let console = self
                .consoles
                .iter()
                .find(|entry| entry.value.panel_id == panel_id)
                .map(|entry| entry.value.panel.clone());
            if let Some(panel) = console {
                let panel = panel.read(cx);
                let profile = panel.profile();
                return (
                    Some(profile.environment),
                    Some(profile.id),
                    panel.active_database().map(str::to_string),
                    Some(panel.agent_focus(cx)),
                );
            }

            let domain_tab = self
                .connection_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id);
            if let Some(tab) = domain_tab {
                match &tab.panel {
                    OpenPanel::Generic(panel) => {
                        let profile = panel.read(cx).profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(AgentFocus::General),
                        );
                    }
                    OpenPanel::Kv(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Queue(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Bucket(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::CiCd(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Mongo(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            panel.database().map(str::to_string),
                            Some(panel.agent_focus()),
                        );
                    }
                    OpenPanel::Log(_) | OpenPanel::Resource(_) | OpenPanel::Diagram(_) => {}
                    OpenPanel::Terminal(panel) => {
                        let panel = panel.read(cx);
                        let profile = panel.profile().clone();
                        return (
                            Some(profile.environment),
                            Some(profile.id),
                            None,
                            Some(AgentFocus::General),
                        );
                    }
                }
            }

            let mongo_tab = self
                .mongo_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id);
            if let Some(tab) = mongo_tab
                && let OpenPanel::Mongo(panel) = &tab.panel
            {
                let panel = panel.read(cx);
                let profile = panel.profile().clone();
                return (
                    Some(profile.environment),
                    Some(profile.id),
                    panel.database().map(str::to_string),
                    Some(panel.agent_focus()),
                );
            }

            let diagram = self
                .diagram_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Diagram(panel) => Some(panel.clone()),
                    _ => None,
                });
            if let Some(panel) = diagram {
                let panel = panel.read(cx);
                let profile = panel.profile();
                return (
                    Some(profile.environment),
                    Some(profile.id),
                    panel.database().map(str::to_string),
                    Some(AgentFocus::General),
                );
            }

            let log_connection = self
                .log_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Log(panel) => Some(panel.read(cx).connection_id()),
                    _ => None,
                });
            if let Some(id) = log_connection {
                let profile = self.profiles.read(cx).profile(id).cloned();
                return (
                    profile.as_ref().map(|profile| profile.environment),
                    Some(id),
                    None,
                    Some(AgentFocus::General),
                );
            }

            let resource_panel = self
                .resource_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Resource(panel) => Some(panel.clone()),
                    _ => None,
                });
            if let Some(panel) = resource_panel {
                let panel = panel.read(cx);
                let id = panel.connection_id();
                let profile = self.profiles.read(cx).profile(id).cloned();
                return (
                    profile.as_ref().map(|profile| profile.environment),
                    Some(id),
                    None,
                    Some(panel.agent_focus()),
                );
            }

            let terminal_panel = self
                .terminal_panels
                .values()
                .find(|tab| tab.panel_id() == panel_id)
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Terminal(panel) => Some(panel.clone()),
                    _ => None,
                });
            if let Some(panel) = terminal_panel {
                let panel = panel.read(cx);
                let profile = panel.profile();
                return (
                    Some(profile.environment),
                    Some(profile.id),
                    None,
                    Some(AgentFocus::General),
                );
            }
        }

        if let Some(id) = self.profiles.read(cx).selected {
            let profile = self.profiles.read(cx).profile(id).cloned();
            return (
                profile.as_ref().map(|profile| profile.environment),
                Some(id),
                None,
                Some(AgentFocus::General),
            );
        }
        (None, None, None, None)
    }

    fn sync_copilot_context(&mut self, cx: &mut Context<Self>) {
        let (environment, connection, database, focus) = self.active_copilot_context(cx);
        self.copilot.update(cx, |copilot, cx| {
            copilot.set_context(environment, connection, database, focus, cx);
        });
    }

    fn open_copilot_for_focus(
        &mut self,
        focus: AgentFocus,
        prompt: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if prompt.is_some() && self.copilot.read(cx).is_running() {
            self.copilot.update(cx, |panel, cx| panel.notify_busy(cx));
            cx.notify();
            return;
        }
        if !self.copilot_open {
            self.start_copilot_transition(true, cx);
        }
        let (environment, connection, database) = match &focus {
            AgentFocus::General => {
                let (environment, connection, database, _) = self.active_copilot_context(cx);
                (environment, connection, database)
            }
            AgentFocus::Sql {
                connection,
                database,
                ..
            } => {
                let environment = self
                    .profiles
                    .read(cx)
                    .profile(*connection)
                    .map(|profile| profile.environment);
                (environment, Some(*connection), database.clone())
            }
            AgentFocus::Document {
                connection,
                database,
                ..
            } => {
                let environment = self
                    .profiles
                    .read(cx)
                    .profile(*connection)
                    .map(|profile| profile.environment);
                (environment, Some(*connection), database.clone())
            }
            AgentFocus::Queue { connection, .. }
            | AgentFocus::Resource { connection, .. }
            | AgentFocus::Key { connection, .. }
            | AgentFocus::Object { connection, .. }
            | AgentFocus::Build { connection, .. } => {
                let environment = self
                    .profiles
                    .read(cx)
                    .profile(*connection)
                    .map(|profile| profile.environment);
                (environment, Some(*connection), None)
            }
        };
        let focus_for_panel = focus.clone();
        self.copilot.update(cx, |copilot, cx| {
            copilot.set_context(
                environment,
                connection,
                database,
                Some(focus_for_panel.clone()),
                cx,
            );
            if let Some(prompt) = prompt {
                copilot.launch_with_prompt(prompt, Some(focus_for_panel), window, cx);
            } else {
                cx.notify();
            }
        });
        self.mark_session_dirty(cx);
        cx.notify();
    }

    fn on_copilot_event(
        &mut self,
        event: CopilotEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            CopilotEvent::CloseRequested => self.close_copilot(cx),
            CopilotEvent::OpenAiSettings => self.open_ai_settings_dialog(window, cx),
            CopilotEvent::InsertSql {
                connection,
                database,
                sql,
            } => {
                let switch_database = database.is_some();
                if let Some(panel) =
                    self.reuse_or_open_console(connection, database, switch_database, window, cx)
                {
                    panel.update(cx, |panel, cx| panel.insert_text(&sql, window, cx));
                }
            }
            CopilotEvent::RunSql {
                connection,
                database,
                sql,
            } => {
                let switch_database = database.is_some();
                let existing_has_sql = self
                    .consoles
                    .most_recent(connection)
                    .is_some_and(|entry| !entry.value.panel.read(cx).editor_is_empty(cx));
                let panel = if existing_has_sql {
                    // Never overwrite SQL the user already has in their console; open a fresh one.
                    self.open_new_console(connection, database, window, cx)
                } else {
                    self.reuse_or_open_console(connection, database, switch_database, window, cx)
                };
                if let Some(panel) = panel {
                    panel.update(cx, |panel, cx| panel.run_proposed_sql(sql, window, cx));
                }
            }
        }
    }

    /// Opens a new SQL console on whichever connection the current focus or selection targets.
    fn new_query_console(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let explorer_handle = self.explorer.read(cx).focus_handle(cx);
        let explorer_focused =
            explorer_handle.is_focused(window) || explorer_handle.contains_focused(window, cx);
        let explorer_target = self.explorer.read(cx).console_target(cx);

        let focused_console = if explorer_focused {
            None
        } else {
            self.consoles.iter().find_map(|entry| {
                let panel = entry.value.panel.read(cx);
                panel
                    .focus_handle(cx)
                    .contains_focused(window, cx)
                    .then(|| {
                        (
                            entry.connection_id,
                            panel.active_database().map(str::to_string),
                        )
                    })
            })
        };

        let target = if explorer_focused {
            explorer_target
        } else if focused_console.is_some() {
            focused_console
        } else if explorer_target.is_some() {
            explorer_target
        } else {
            self.consoles.most_recent_any().map(|entry| {
                let panel = entry.value.panel.read(cx);
                (
                    entry.connection_id,
                    panel.active_database().map(str::to_string),
                )
            })
        };

        if let Some((connection_id, database)) = target {
            self.new_console(connection_id, database, window, cx);
        } else {
            self.profiles.update(cx, |model, cx| {
                model.set_status(
                    StatusMessage::success("Select a PostgreSQL or MSSQL connection"),
                    cx,
                );
            });
        }
    }

    fn report_theme_status(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.profiles
            .update(cx, |model, cx| model.set_status(message, cx));
        cx.notify();
    }

    fn import_theme_from_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(SharedString::from("Import Theme (.json)")),
        });
        cx.spawn_in(window, async move |this, cx| {
            let paths = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.report_theme_status(
                            StatusMessage::error(format!(
                                "Could not open the file picker: {error}"
                            )),
                            cx,
                        );
                    });
                    return;
                }
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let Ok(import_task) = this.update_in(cx, |_, _, cx| {
                let path = path.clone();
                runtime::spawn_blocking_io(cx, move || theme::import_theme_from_path(&path))
            }) else {
                return;
            };
            let result = import_task.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(entry) => {
                    let applied = theme::apply_theme(&entry.id, Some(window), cx);
                    let message = if applied {
                        StatusMessage::success(format!("Imported theme \"{}\"", entry.name))
                    } else {
                        StatusMessage::error(format!(
                            "Imported theme \"{}\" but could not apply it",
                            entry.name
                        ))
                    };
                    this.report_theme_status(message, cx);
                }
                Err(error) => {
                    this.report_theme_status(
                        StatusMessage::error(format!("Theme import failed: {error}")),
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    fn export_active_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let json = match theme::export_active_theme_json(cx) {
            Ok(json) => json,
            Err(error) => {
                self.report_theme_status(
                    StatusMessage::error(format!("Theme export failed: {error}")),
                    cx,
                );
                return;
            }
        };
        let suggested_name = format!("{}.json", theme::active_theme_id(cx));
        let directory = default_theme_export_dir();
        let receiver = cx.prompt_for_new_path(&directory, Some(&suggested_name));
        cx.spawn_in(window, async move |this, cx| {
            let path = match receiver.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => return,
                Ok(Err(error)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.report_theme_status(
                            StatusMessage::error(format!(
                                "Could not open the file picker: {error}"
                            )),
                            cx,
                        );
                    });
                    return;
                }
            };
            let display_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let Ok(write) = this.update_in(cx, |_, _, cx| {
                let path = path.clone();
                runtime::spawn_blocking_io(cx, move || -> CoreResult<()> {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&path, json.as_bytes())?;
                    Ok(())
                })
            }) else {
                return;
            };
            let outcome = write.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                let message = match outcome {
                    Ok(()) => StatusMessage::success(format!("Exported theme to {display_name}")),
                    Err(error) => StatusMessage::error(format!("Theme export failed: {error}")),
                };
                this.report_theme_status(message, cx);
            });
        })
        .detach();
    }

    fn open_themes_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let task = runtime::spawn_blocking_io(cx, theme::open_themes_folder);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                let message = match outcome {
                    Ok(path) => {
                        StatusMessage::success(format!("Opened themes folder: {}", path.display()))
                    }
                    Err(error) => {
                        StatusMessage::error(format!("Could not open themes folder: {error}"))
                    }
                };
                this.report_theme_status(message, cx);
            });
        })
        .detach();
    }

    fn render_title_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let active_theme_id = theme::active_theme_id(cx);
        let all_themes = theme::list_themes();
        let builtin_themes: Vec<_> = all_themes
            .iter()
            .filter(|entry| !entry.is_custom)
            .cloned()
            .collect();
        let custom_themes: Vec<_> = all_themes
            .iter()
            .filter(|entry| entry.is_custom)
            .cloned()
            .collect();
        let workspace = cx.entity().downgrade();
        TitleBar::new()
            .bg(theme.title_bar)
            .border_color(theme.title_bar)
            // Full screen hides the macOS window buttons, so the room kept for them goes too.
            .when(
                cfg!(target_os = "macos") && window.is_fullscreen(),
                |title_bar| title_bar.pl(px(12.)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .items_center()
                    .gap_2()
                    // The button is an interactive island inside TitleBar's Drag area, so
                    // Windows WM_NCHITTEST treats it as HTCLIENT instead of HTCAPTION.
                    .child(
                        h_flex().occlude().child(
                            Button::new("titlebar-toggle-sidebar")
                                .debug_selector(|| "titlebar-toggle-sidebar".to_string())
                                .ghost()
                                .small()
                                .icon(IconName::PanelLeft)
                                .accessibility_label("Toggle sidebar")
                                .tooltip(format!(
                                    "Toggle sidebar ({})",
                                    shortcuts::label(shortcuts::TOGGLE_SIDEBAR)
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx))),
                        ),
                    )
                    .child(img(brand::LOGO_PATH).size(px(18.)).flex_shrink_0())
                    .child(div().text_sm().font_semibold().child("Kestrel")),
            )
            .child(
                h_flex()
                    .gap_2()
                    .pr_2()
                    .items_center()
                    // Block hit-testing against TitleBar's underlying Drag area so
                    // Windows WM_NCHITTEST treats these buttons as HTCLIENT, not HTCAPTION.
                    .occlude()
                    .child(
                        Button::new("titlebar-copilot-toggle")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::Sparkles))
                            .selected(self.copilot_open)
                            .accessibility_label("Toggle AI Copilot")
                            .tooltip(format!(
                                "Toggle AI Copilot ({})",
                                shortcuts::label(shortcuts::TOGGLE_COPILOT)
                            ))
                            .debug_selector(|| "titlebar-copilot-toggle".to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_copilot(cx))),
                    )
                    .child(
                        Button::new("titlebar-toggle-theme")
                            .small()
                            .ghost()
                            .icon(Icon::from(Lucide::Contrast))
                            .accessibility_label("Theme")
                            .tooltip(format!(
                                "Switch theme ({})",
                                shortcuts::label(shortcuts::TOGGLE_THEME)
                            ))
                            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                                let mut menu = menu.min_w(px(230.));
                                for entry in &builtin_themes {
                                    menu = menu.item(theme_menu_item(
                                        entry.clone(),
                                        entry.id == active_theme_id,
                                    ));
                                }
                                if !custom_themes.is_empty() {
                                    menu = menu.separator();
                                    for entry in &custom_themes {
                                        menu = menu.item(theme_menu_item(
                                            entry.clone(),
                                            entry.id == active_theme_id,
                                        ));
                                    }
                                }
                                let import_workspace = workspace.clone();
                                let export_workspace = workspace.clone();
                                let folder_workspace = workspace.clone();
                                menu.separator()
                                    .item(PopupMenuItem::new("Import Theme (.json)…").on_click(
                                        move |_, window, cx| {
                                            let _ = import_workspace.update(cx, |this, cx| {
                                                this.import_theme_from_file(window, cx);
                                            });
                                        },
                                    ))
                                    .item(PopupMenuItem::new("Export Current Theme…").on_click(
                                        move |_, window, cx| {
                                            let _ = export_workspace.update(cx, |this, cx| {
                                                this.export_active_theme(window, cx);
                                            });
                                        },
                                    ))
                                    .item(PopupMenuItem::new("Open Themes Folder").on_click(
                                        move |_, window, cx| {
                                            let _ = folder_workspace.update(cx, |this, cx| {
                                                this.open_themes_folder(window, cx);
                                            });
                                        },
                                    ))
                            }),
                    ),
            )
    }

    fn render_workspace_body(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.sidebar_collapsed && self.sidebar_animating_collapse {
            let from_w = self.sidebar_width;
            let to_w = px(0.);
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .size_full()
                                .pr(islands::HALF_GAP)
                                .child(islands::island(
                                    "explorer-island",
                                    islands::RADIUS,
                                    self.explorer.clone(),
                                    cx,
                                )),
                        )
                        .with_animation(
                            ("sidebar-collapse-anim", self.sidebar_anim_seq),
                            Animation::new(SIDEBAR_TOGGLE_ANIMATION).with_easing(ease_out_quint()),
                            move |el, t| {
                                el.w(from_w + (to_w - from_w) * t)
                                    .mr(islands::HALF_GAP * (1.0 - t))
                            },
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_and_copilot(cx)),
                )
                .into_any_element()
        } else if self.sidebar_collapsed {
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_and_copilot(cx)),
                )
                .into_any_element()
        } else if self.sidebar_animating_expand {
            let from_w = px(0.);
            let to_w = self.sidebar_width;
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .flex_shrink_0()
                        .overflow_hidden()
                        .child(
                            div()
                                .size_full()
                                .pr(islands::HALF_GAP)
                                .child(islands::island(
                                    "explorer-island",
                                    islands::RADIUS,
                                    self.explorer.clone(),
                                    cx,
                                )),
                        )
                        .with_animation(
                            ("sidebar-expand-anim", self.sidebar_anim_seq),
                            Animation::new(SIDEBAR_TOGGLE_ANIMATION).with_easing(ease_out_quint()),
                            move |el, t| {
                                el.w(from_w + (to_w - from_w) * t).mr(islands::HALF_GAP * t)
                            },
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(self.render_center_and_copilot(cx)),
                )
                .into_any_element()
        } else {
            let workspace = cx.weak_entity();
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px(islands::GAP)
                .pt(islands::GAP)
                .pb(px(2.))
                .overflow_hidden()
                .child(
                    div().flex_1().min_w_0().h_full().child(
                        h_resizable("workspace-split")
                            .with_state(&self.sidebar_state)
                            .with_handle_appearance(islands::gutter_handle())
                            .on_resize(move |state, _window, cx| {
                                let Some(width) = state.read(cx).sizes().first().copied() else {
                                    return;
                                };
                                let width = clamp_sidebar_width(width);
                                let _ = workspace.update(cx, |this, cx| {
                                    if this.sidebar_width != width {
                                        this.sidebar_width = width;
                                        this.mark_session_dirty(cx);
                                    }
                                });
                            })
                            .child(
                                resizable_panel()
                                    .size(self.sidebar_width)
                                    .size_range(SIDEBAR_MIN_WIDTH..SIDEBAR_MAX_WIDTH)
                                    .child(div().size_full().pr(islands::HALF_GAP).child(
                                        islands::island(
                                            "explorer-island",
                                            islands::RADIUS,
                                            self.explorer.clone(),
                                            cx,
                                        ),
                                    )),
                            )
                            .child(
                                resizable_panel().child(
                                    div()
                                        .size_full()
                                        .pl(islands::HALF_GAP)
                                        .child(self.render_center_and_copilot(cx)),
                                ),
                            ),
                    ),
                )
                .into_any_element()
        }
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let dock_press = self.dock_press.clone();

        v_flex()
            .id("kestrel-workspace")
            // The first child sees every press before the tab groups do. A listener on this element
            // would miss presses on controls that occlude it.
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, (), window, _| {
                        window.on_mouse_event(move |_: &MouseDownEvent, phase, _, _| {
                            if phase == DispatchPhase::Capture {
                                dock_press.clear();
                            }
                        });
                    },
                )
                .absolute()
                .size_0(),
            )
            .size_full()
            .bg(islands::canvas(cx))
            .text_color(theme.foreground)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                this.close_active_tab(window, cx);
            }))
            .on_action(cx.listener(|this, action: &SelectTab, window, cx| {
                this.select_tab(action.0, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReopenClosedTab, window, cx| {
                this.reopen_closed_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewConnection, window, cx| {
                this.open_service_picker(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewQueryConsole, window, cx| {
                this.new_query_console(window, cx);
            }))
            .on_action(cx.listener(|_: &mut Self, _: &ToggleTheme, window, cx| {
                theme::toggle_theme(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.toggle_sidebar(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleCopilot, _, cx| {
                this.toggle_copilot(cx);
            }))
            .child(self.render_title_bar(window, cx))
            .child(self.render_workspace_body(cx))
            .child(self.status_bar.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::dock::{DockPlacement, Panel as _, PanelId};
    use gpui_kit::component::{Placement, Root};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext, px};
    use kestrel_core::{
        AdminObjectKind, AgentFocus, AiAssistant, AppliedUpdate, AuthMethod, AvailableUpdate,
        BuildStatus, BuildSummary, CiCdProvider, CollectionIndexInfo, CollectionRef,
        CollectionType, ColumnMeta, ConnectionColor, ConnectionProfile, ConnectionProvider,
        CoreError, CoreResult, DiagramColumn, DiagramRelation, DiagramSchema, DiagramScope,
        DiagramTable, Dialect, DocumentAggregateRequest, DocumentFindRequest, DocumentPage,
        DocumentProvider, DocumentRow, Environment, ExchangeInfo, InMemoryProfileStore,
        InMemorySecretStore, InstallMode, JobSummary, ObjectData, ObjectEntry,
        ObjectStorageProvider, PeekedMessage, PrincipalInfo, ProfileService, ProfileStore,
        ProviderFactory, ProviderRegistry, PublishOutcome, PublishRequest, QueryRequest, QueueInfo,
        QueueProvider, ResourceDetail, ResourceKind, ResourceProvider, ResourceRef,
        ResourceSummary, RoutineKind, RoutineRef, SecretKey, SecretStore, ServiceKind,
        ShellContext, SqlProposal, SqlProvider, SqlVerification, SshHostKey, SshHostKeyStore,
        StagedUpdate, TableId, TableRef, TabularResult, TlsMode, TriggerOutcome,
    };
    use kestrel_terminal::{
        EventSink, ExternalTerminalLauncher, PreparedShell, ShellSpec, TermHandle, TerminalBackend,
        TerminalSession, TerminalSize,
    };
    use uuid::Uuid;

    use super::{
        OpenPanel, PanelFlavor, ResourceRoute, SessionPhase, WorkspaceView,
        connection_parameters_changed, is_sql_kind, panel_flavor_for, panel_group, route_resource,
    };
    use crate::connections::{ConnectionEvent, ConnectionStatus};
    use crate::dialogs::PendingHostKeyRetry;
    use crate::explorer::ExplorerEvent;
    use crate::panels::{
        DiagramLoadState, DiagramPanel, K8sTerminalState, SqlPanel, TerminalServices,
    };
    use crate::runtime::TokioRuntime;
    use crate::session::{
        LoadOutcome, MongoTabMode, ResultSplitOrientation, SESSION_VERSION, SavedCopilot,
        SavedSidebar, SavedTab, SessionStore, SharedSessionStore, WorkspaceSession,
    };
    use crate::state::AppServices;
    use crate::update::test_support::FakeUpdateService;
    use crate::update::{UpdateServices, UpdateState};
    use crate::{
        CloseTab, NewConnection, NewQueryConsole, ReopenClosedTab, ToggleCopilot, ToggleSidebar,
    };

    #[test]
    fn only_sql_server_kinds_use_the_sql_panel() {
        assert!(is_sql_kind(ServiceKind::Postgres));
        assert!(is_sql_kind(ServiceKind::Mssql));
        assert!(is_sql_kind(ServiceKind::MySql));
        assert!(!is_sql_kind(ServiceKind::Kubernetes));
        assert!(!is_sql_kind(ServiceKind::Redis));
        assert!(!is_sql_kind(ServiceKind::RabbitMq));
        assert!(!is_sql_kind(ServiceKind::Minio));
        assert!(!is_sql_kind(ServiceKind::Jenkins));
        assert!(!is_sql_kind(ServiceKind::MongoDb));
    }

    #[test]
    fn registered_service_kinds_route_to_their_domain_panel() {
        assert_eq!(
            panel_flavor_for(ServiceKind::Postgres, true),
            PanelFlavor::Sql
        );
        assert_eq!(panel_flavor_for(ServiceKind::Mssql, true), PanelFlavor::Sql);
        assert_eq!(panel_flavor_for(ServiceKind::MySql, true), PanelFlavor::Sql);
        assert_eq!(panel_flavor_for(ServiceKind::Redis, true), PanelFlavor::Kv);
        assert_eq!(
            panel_flavor_for(ServiceKind::RabbitMq, true),
            PanelFlavor::Queue
        );
        assert_eq!(
            panel_flavor_for(ServiceKind::Minio, true),
            PanelFlavor::Bucket
        );
        assert_eq!(
            panel_flavor_for(ServiceKind::Jenkins, true),
            PanelFlavor::CiCd
        );
        assert_eq!(
            panel_flavor_for(ServiceKind::Kubernetes, true),
            PanelFlavor::Generic,
            "Kubernetes keeps the generic connection panel"
        );
        assert_eq!(
            panel_flavor_for(ServiceKind::MongoDb, true),
            PanelFlavor::Document,
            "MongoDB opens the document collection panel"
        );
    }

    #[test]
    fn missing_providers_fall_back_to_the_generic_panel() {
        for kind in ServiceKind::ALL {
            assert_eq!(
                panel_flavor_for(kind, false),
                PanelFlavor::Generic,
                "{kind:?} without a registered provider cannot open a domain panel"
            );
        }
    }

    #[test]
    fn exploration_inspects_route_to_the_open_domain_panel() {
        let database = ResourceRef {
            kind: ResourceKind::Other("Database".to_string()),
            namespace: None,
            name: "db3".to_string(),
        };
        assert_eq!(
            route_resource(PanelFlavor::Kv, &database),
            ResourceRoute::KvDatabase(3)
        );

        let vhost = ResourceRef {
            kind: ResourceKind::Other("VHost".to_string()),
            namespace: None,
            name: "/".to_string(),
        };
        assert_eq!(
            route_resource(PanelFlavor::Queue, &vhost),
            ResourceRoute::QueueVHost("/".to_string())
        );

        let bucket = ResourceRef {
            kind: ResourceKind::Other("Bucket".to_string()),
            namespace: None,
            name: "photos".to_string(),
        };
        assert_eq!(
            route_resource(PanelFlavor::Bucket, &bucket),
            ResourceRoute::Bucket("photos".to_string())
        );

        let job = ResourceRef {
            kind: ResourceKind::Other("Job".to_string()),
            namespace: Some("team".to_string()),
            name: "deploy".to_string(),
        };
        assert_eq!(
            route_resource(PanelFlavor::CiCd, &job),
            ResourceRoute::CiCdJob("team/deploy".to_string())
        );
    }

    #[test]
    fn kubernetes_and_unknown_labels_keep_the_resource_viewer() {
        let pod = ResourceRef {
            kind: ResourceKind::Pod,
            namespace: Some("payments".to_string()),
            name: "api-0".to_string(),
        };
        assert_eq!(
            route_resource(PanelFlavor::Generic, &pod),
            ResourceRoute::Resource
        );

        let database = ResourceRef {
            kind: ResourceKind::Other("Database".to_string()),
            namespace: None,
            name: "0".to_string(),
        };
        assert_eq!(
            route_resource(PanelFlavor::Bucket, &database),
            ResourceRoute::Resource,
            "a mismatched label must not open another provider's panel"
        );

        let unknown = ResourceRef {
            kind: ResourceKind::Other("CronJob".to_string()),
            namespace: None,
            name: "cleanup".to_string(),
        };
        assert_eq!(
            route_resource(PanelFlavor::CiCd, &unknown),
            ResourceRoute::Resource
        );
    }

    #[test]
    fn connection_edits_only_reconnect_when_the_endpoint_changes() {
        let profile = ConnectionProfile::new(
            "app",
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );

        let mut renamed = profile.clone();
        renamed.name = "renamed".to_string();
        renamed.environment = Environment::Test;
        renamed.tags = vec!["edited".to_string()];
        assert!(!connection_parameters_changed(&profile, &renamed));

        let mut moved = profile.clone();
        moved.host = "db.internal".to_string();
        assert!(connection_parameters_changed(&profile, &moved));

        let mut read_only = profile.clone();
        read_only.read_only = !profile.read_only;
        assert!(connection_parameters_changed(&profile, &read_only));

        let mut filtered = profile.clone();
        filtered.visible_databases = Some(vec!["analytics".to_string()]);
        assert!(
            !connection_parameters_changed(&profile, &filtered),
            "changing database visibility must never reconnect"
        );

        let mut colored = profile.clone();
        colored.color = Some(ConnectionColor::Rose);
        assert!(
            !connection_parameters_changed(&profile, &colored),
            "changing only the accent color must never reconnect"
        );

        let mut auth_source = profile.clone();
        auth_source.auth_source = Some("admin".to_string());
        assert!(
            connection_parameters_changed(&profile, &auth_source),
            "changing auth_source must reconnect"
        );

        let mut tls = profile.clone();
        tls.tls = TlsMode::Require;
        assert!(
            connection_parameters_changed(&profile, &tls),
            "changing the TLS mode must reconnect"
        );

        let mut ssh = profile.clone();
        ssh.ssh = Some(kestrel_core::SshTunnel {
            host: "bastion.internal".to_string(),
            port: 22,
            username: "ops".to_string(),
            auth: kestrel_core::SshAuth::Agent,
        });
        assert!(
            connection_parameters_changed(&profile, &ssh),
            "enabling the SSH bastion must reconnect"
        );

        let mut ssh_host = ssh.clone();
        ssh_host.ssh.as_mut().expect("ssh").host = "other-bastion.internal".to_string();
        assert!(
            connection_parameters_changed(&ssh, &ssh_host),
            "changing the SSH bastion host must reconnect"
        );

        let mut ssh_port = ssh.clone();
        ssh_port.ssh.as_mut().expect("ssh").port = 2222;
        assert!(
            connection_parameters_changed(&ssh, &ssh_port),
            "changing the SSH bastion port must reconnect"
        );

        let mut ssh_username = ssh.clone();
        ssh_username.ssh.as_mut().expect("ssh").username = "deploy".to_string();
        assert!(
            connection_parameters_changed(&ssh, &ssh_username),
            "changing the SSH bastion username must reconnect"
        );

        let mut ssh_auth = ssh.clone();
        ssh_auth.ssh.as_mut().expect("ssh").auth = kestrel_core::SshAuth::PrivateKey {
            path: "~/.ssh/id_ed25519".to_string(),
            passphrase_secret_key: None,
        };
        assert!(
            connection_parameters_changed(&ssh, &ssh_auth),
            "changing the SSH authentication method must reconnect"
        );
    }

    #[gpui_kit::test]
    fn editing_ssh_bastion_settings_reconnects_the_active_connection(cx: &mut TestAppContext) {
        let mut profile = test_profile("tunneled");
        profile.ssh = Some(kestrel_core::SshTunnel {
            host: "bastion-a.internal".to_string(),
            port: 22,
            username: "ops".to_string(),
            auth: kestrel_core::SshAuth::Agent,
        });
        let id = profile.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) =
            build_workspace_with(cx, vec![profile.clone()], None, counters.clone());

        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| this.connections.read(cx).is_connected(id))
        });
        assert_eq!(counters.connects(), 1);

        let mut edited = profile.clone();
        edited.ssh.as_mut().expect("ssh").host = "bastion-b.internal".to_string();
        save_profile_from_model(&workspace, vcx, edited);
        settle(vcx, |vcx| {
            counters.connects() >= 2
                && workspace.read_with(vcx, |this, cx| this.connections.read(cx).is_connected(id))
        });
        assert_eq!(
            counters.connects(),
            2,
            "editing the SSH bastion must reconnect the active session"
        );
    }

    #[gpui_kit::test]
    fn host_key_prompt_deduplicates_and_trust_retries_all_profiles(cx: &mut TestAppContext) {
        let first = test_profile("first");
        let second = test_profile("second");
        let first_id = first.id;
        let second_id = second.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) =
            build_workspace_with(cx, vec![first, second], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let key = test_host_key("bastion.internal", "SHA256:dedup");

        emit_host_key_unknown(&workspace, vcx, first_id, key.clone());
        emit_host_key_unknown(&workspace, vcx, second_id, key.clone());
        render_workspace(vcx);

        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_some(),
            "unknown host key opens the confirmation modal"
        );
        let (retries, active_key, queued) = workspace.read_with(vcx, |this, _| {
            let active = this.host_key_prompts.active().expect("active prompt");
            (
                active.retries.clone(),
                active.host_key.clone(),
                this.host_key_prompts.queued_len(),
            )
        });
        assert_eq!(
            retries,
            vec![
                PendingHostKeyRetry {
                    profile_id: first_id,
                    database: None,
                },
                PendingHostKeyRetry {
                    profile_id: second_id,
                    database: None,
                },
            ]
        );
        assert_eq!(active_key, key);
        assert_eq!(queued, 0, "duplicate keys share one prompt");
        assert!(host_keys.trusted().is_empty());
        assert_eq!(counters.connects(), 0);

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);

        assert_eq!(host_keys.trusted(), vec![key]);
        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_none(),
            "trusting the last prompt closes the modal"
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let manager = this.connections.read(cx);
                manager.is_connected(first_id) && manager.is_connected(second_id)
            })
        });
        assert_eq!(
            counters.connects(),
            2,
            "trusting a deduplicated prompt retries every queued profile"
        );
    }

    #[gpui_kit::test]
    fn cancelling_host_key_prompt_does_not_trust_or_retry(cx: &mut TestAppContext) {
        let profile = test_profile("cancel");
        let id = profile.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let key = test_host_key("bastion.internal", "SHA256:cancel");

        emit_host_key_unknown(&workspace, vcx, id, key);
        render_workspace(vcx);
        assert!(vcx.debug_bounds("ssh-host-key-dialog").is_some());

        click_debug_id(vcx, "ssh-host-key-cancel");
        render_workspace(vcx);

        assert!(
            host_keys.trusted().is_empty(),
            "cancelling must never trust the presented key"
        );
        assert_eq!(counters.connects(), 0);
        assert!(vcx.debug_bounds("ssh-host-key-dialog").is_none());
        assert!(workspace.read_with(vcx, |this, _| { this.host_key_prompts.active().is_none() }));
    }

    #[gpui_kit::test]
    fn different_host_keys_queue_and_show_next(cx: &mut TestAppContext) {
        let first = test_profile("first");
        let second = test_profile("second");
        let first_id = first.id;
        let second_id = second.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) =
            build_workspace_with(cx, vec![first, second], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let first_key = test_host_key("bastion-a.internal", "SHA256:first");
        let second_key = test_host_key("bastion-b.internal", "SHA256:second");

        emit_host_key_unknown(&workspace, vcx, first_id, first_key.clone());
        emit_host_key_unknown(&workspace, vcx, second_id, second_key.clone());
        render_workspace(vcx);

        let first_view = workspace.read_with(vcx, |this, _| {
            this.host_key_dialog_view.clone().expect("dialog view")
        });
        assert_eq!(
            first_view.read_with(vcx, |view, _| view.host_key().clone()),
            first_key
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| { this.host_key_prompts.queued_len() }),
            1
        );

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);
        assert_eq!(host_keys.trusted(), vec![first_key.clone()]);
        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_some(),
            "the queued prompt is shown after the first one is resolved"
        );
        assert_eq!(
            first_view.read_with(vcx, |view, _| view.host_key().clone()),
            first_key,
            "the closed dialog view is never mutated to show the next key"
        );
        let second_view = workspace.read_with(vcx, |this, _| {
            this.host_key_dialog_view
                .clone()
                .expect("fresh dialog view for the next prompt")
        });
        assert_eq!(
            second_view.read_with(vcx, |view, _| view.host_key().clone()),
            second_key
        );
        let active_retries = workspace.read_with(vcx, |this, _| {
            this.host_key_prompts
                .active()
                .expect("second active prompt")
                .retries
                .clone()
        });
        assert_eq!(
            active_retries,
            vec![PendingHostKeyRetry {
                profile_id: second_id,
                database: None,
            }]
        );

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);
        assert_eq!(host_keys.trusted(), vec![first_key, second_key]);
        assert!(vcx.debug_bounds("ssh-host-key-dialog").is_none());
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let manager = this.connections.read(cx);
                manager.is_connected(first_id) && manager.is_connected(second_id)
            })
        });
    }

    #[gpui_kit::test]
    fn dismissing_host_key_prompt_with_escape_reopens_for_the_same_key(cx: &mut TestAppContext) {
        let profile = test_profile("dismiss");
        let id = profile.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let key = test_host_key("bastion.internal", "SHA256:dismiss");

        emit_host_key_unknown(&workspace, vcx, id, key.clone());
        render_workspace(vcx);
        assert!(vcx.debug_bounds("ssh-host-key-dialog").is_some());

        vcx.update(|window, cx| window.press("escape", cx));
        render_workspace(vcx);

        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_none(),
            "Escape closes the host key modal"
        );
        assert!(workspace.read_with(vcx, |this, _| {
            this.host_key_prompts.active().is_none()
                && this.host_key_dialog_id.is_none()
                && this.host_key_dialog_view.is_none()
        }));
        assert!(host_keys.trusted().is_empty());
        assert_eq!(counters.connects(), 0);

        emit_host_key_unknown(&workspace, vcx, id, key.clone());
        render_workspace(vcx);

        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_some(),
            "a repeated unknown key reopens the modal after a dismissal"
        );
        let view = workspace.read_with(vcx, |this, _| {
            this.host_key_dialog_view.clone().expect("dialog view")
        });
        assert_eq!(view.read_with(vcx, |view, _| view.host_key().clone()), key);

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);
        assert_eq!(host_keys.trusted(), vec![key]);
    }

    #[gpui_kit::test]
    fn dismissing_host_key_prompt_with_escape_shows_the_queued_key(cx: &mut TestAppContext) {
        let first = test_profile("first");
        let second = test_profile("second");
        let first_id = first.id;
        let second_id = second.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) =
            build_workspace_with(cx, vec![first, second], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let first_key = test_host_key("bastion-a.internal", "SHA256:first");
        let second_key = test_host_key("bastion-b.internal", "SHA256:second");

        emit_host_key_unknown(&workspace, vcx, first_id, first_key);
        emit_host_key_unknown(&workspace, vcx, second_id, second_key.clone());
        render_workspace(vcx);
        assert!(vcx.debug_bounds("ssh-host-key-dialog").is_some());

        vcx.update(|window, cx| window.press("escape", cx));
        render_workspace(vcx);

        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_some(),
            "dismissing the first prompt opens the next queued one"
        );
        let view = workspace.read_with(vcx, |this, _| {
            this.host_key_dialog_view
                .clone()
                .expect("fresh dialog view for the queued key")
        });
        assert_eq!(
            view.read_with(vcx, |view, _| view.host_key().clone()),
            second_key
        );
        assert!(workspace.read_with(vcx, |this, _| {
            this.host_key_prompts
                .active()
                .is_some_and(|prompt| prompt.host_key == second_key)
                && this.host_key_prompts.queued_len() == 0
        }));
        assert!(host_keys.trusted().is_empty());
        assert_eq!(counters.connects(), 0);
    }

    #[gpui_kit::test]
    fn trusting_one_fingerprint_evicts_other_fingerprints_for_same_endpoint(
        cx: &mut TestAppContext,
    ) {
        let first = test_profile("first");
        let second = test_profile("second");
        let first_id = first.id;
        let second_id = second.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) =
            build_workspace_with(cx, vec![first, second], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let first_key = test_host_key("Bastion.Internal", "SHA256:first");
        let second_key = test_host_key("bastion.internal", "SHA256:second");

        emit_host_key_unknown(&workspace, vcx, first_id, first_key.clone());
        emit_host_key_unknown(&workspace, vcx, second_id, second_key);
        render_workspace(vcx);

        assert!(workspace.read_with(vcx, |this, _| {
            this.host_key_prompts
                .active()
                .is_some_and(|prompt| prompt.host_key == first_key)
                && this.host_key_prompts.queued_len() == 1
        }));

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);

        assert_eq!(
            host_keys.trusted(),
            vec![first_key],
            "only the exact key shown is trusted"
        );
        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_none(),
            "the different fingerprint must not open a second trust prompt"
        );
        assert!(workspace.read_with(vcx, |this, _| {
            this.host_key_prompts.active().is_none() && this.host_key_prompts.queued_len() == 0
        }));
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let manager = this.connections.read(cx);
                manager.is_connected(first_id) && manager.is_connected(second_id)
            })
        });
        assert_eq!(
            counters.connects(),
            2,
            "the evicted prompt's profile is retried against the host-key store"
        );
    }

    #[gpui_kit::test]
    fn host_key_trust_failure_keeps_the_modal_and_queued_prompts(cx: &mut TestAppContext) {
        let first = test_profile("first");
        let second = test_profile("second");
        let first_id = first.id;
        let second_id = second.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) =
            build_workspace_with(cx, vec![first, second], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        *host_keys
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some("keyring unavailable".to_string());
        let first_key = test_host_key("bastion-a.internal", "SHA256:first");
        let second_key = test_host_key("bastion-b.internal", "SHA256:second");

        emit_host_key_unknown(&workspace, vcx, first_id, first_key.clone());
        emit_host_key_unknown(&workspace, vcx, second_id, second_key);
        render_workspace(vcx);

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);

        assert!(host_keys.trusted().is_empty());
        assert!(
            vcx.debug_bounds("ssh-host-key-dialog").is_some(),
            "a failed trust keeps the modal open"
        );
        assert!(
            vcx.debug_bounds("ssh-host-key-error").is_some(),
            "the trust failure is shown in the modal"
        );
        let view = workspace.read_with(vcx, |this, _| {
            this.host_key_dialog_view.clone().expect("dialog view")
        });
        assert!(view.read_with(vcx, |view, _| {
            view.error()
                .is_some_and(|error| error.contains("keyring unavailable"))
        }));
        assert!(workspace.read_with(vcx, |this, _| {
            let active = this.host_key_prompts.active().expect("active prompt");
            active.host_key == first_key
                && active.retries
                    == vec![PendingHostKeyRetry {
                        profile_id: first_id,
                        database: None,
                    }]
                && this.host_key_prompts.queued_len() == 1
        }));
        assert_eq!(counters.connects(), 0);
    }

    #[gpui_kit::test]
    fn double_clicking_trust_does_not_trust_the_next_queued_key(cx: &mut TestAppContext) {
        let first = test_profile("first");
        let second = test_profile("second");
        let first_id = first.id;
        let second_id = second.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) =
            build_workspace_with(cx, vec![first, second], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let first_key = test_host_key("bastion-a.internal", "SHA256:first");
        let second_key = test_host_key("bastion-b.internal", "SHA256:second");

        emit_host_key_unknown(&workspace, vcx, first_id, first_key.clone());
        emit_host_key_unknown(&workspace, vcx, second_id, second_key.clone());
        render_workspace(vcx);

        vcx.update(|window, cx| {
            window.double_click("ssh-host-key-trust", cx);
        });
        render_workspace(vcx);

        assert_eq!(
            host_keys.trusted(),
            vec![first_key.clone()],
            "the second click must not trust the unseen queued key"
        );
        assert!(vcx.debug_bounds("ssh-host-key-dialog").is_some());
        let view = workspace.read_with(vcx, |this, _| {
            this.host_key_dialog_view
                .clone()
                .expect("fresh dialog for the queued key")
        });
        assert_eq!(
            view.read_with(vcx, |view, _| view.host_key().clone()),
            second_key
        );

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);
        assert_eq!(host_keys.trusted(), vec![first_key, second_key]);
        assert!(vcx.debug_bounds("ssh-host-key-dialog").is_none());
    }

    #[gpui_kit::test]
    fn trusting_database_prompt_retries_that_database_and_skips_missing_profiles(
        cx: &mut TestAppContext,
    ) {
        let profile = test_profile("database");
        let id = profile.id;
        let missing_id = Uuid::new_v4();
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());
        let host_keys = install_recording_host_keys(vcx);
        let key = test_host_key("bastion.internal", "SHA256:database");

        emit_host_key_unknown_for(
            &workspace,
            vcx,
            id,
            Some("analytics".to_string()),
            key.clone(),
        );
        emit_host_key_unknown(&workspace, vcx, missing_id, key.clone());
        render_workspace(vcx);

        click_debug_id(vcx, "ssh-host-key-trust");
        render_workspace(vcx);

        assert_eq!(host_keys.trusted(), vec![key]);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).database_status(id, "analytics")
                    == ConnectionStatus::Ready
            })
        });
        assert_eq!(
            workspace.read_with(vcx, |this, cx| { this.connections.read(cx).status(id) }),
            ConnectionStatus::Idle,
            "only the failed secondary database session was retried"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(missing_id)
            }),
            ConnectionStatus::Idle,
            "deleted profiles are skipped instead of leaving a Failed session"
        );
        assert_eq!(counters.connects(), 1);
    }

    #[gpui_kit::test]
    fn editing_only_the_connection_color_updates_open_panels_without_reconnecting(
        cx: &mut TestAppContext,
    ) {
        let counters = Arc::new(SqlCounters::default());
        let postgres = test_profile("local");
        let postgres_id = postgres.id;
        let minio = test_minio_profile("objects");
        let minio_id = minio.id;
        let (workspace, vcx) =
            build_workspace_with(cx, vec![postgres, minio], None, counters.clone());

        open_new_console(&workspace, vcx, postgres_id, None);
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenConsole {
                connection_id: minio_id,
                database: None,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let manager = this.connections.read(cx);
                manager.status(postgres_id) == ConnectionStatus::Ready
                    && manager.status(minio_id) == ConnectionStatus::Ready
            })
        });
        let connects_before = counters.connects();
        assert_eq!(
            connects_before, 1,
            "only the SQL console opens a provider connection"
        );

        let mut colored_postgres = workspace.read_with(vcx, |this, cx| {
            this.profiles
                .read(cx)
                .profile(postgres_id)
                .expect("postgres profile loaded")
                .clone()
        });
        colored_postgres.color = Some(ConnectionColor::Rose);
        let mut colored_minio = workspace.read_with(vcx, |this, cx| {
            this.profiles
                .read(cx)
                .profile(minio_id)
                .expect("minio profile loaded")
                .clone()
        });
        colored_minio.color = Some(ConnectionColor::Teal);

        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles.update(cx, |model, cx| {
                    model.save(colored_postgres, None, cx).detach();
                    model.save(colored_minio, None, cx).detach();
                });
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let saved = this
                    .profiles
                    .read(cx)
                    .profile(postgres_id)
                    .is_some_and(|profile| profile.color == Some(ConnectionColor::Rose))
                    && this
                        .profiles
                        .read(cx)
                        .profile(minio_id)
                        .is_some_and(|profile| profile.color == Some(ConnectionColor::Teal));
                let sql_updated = !this.consoles.is_empty()
                    && this.consoles.iter().all(|entry| {
                        entry.value.panel.read(cx).profile().color == Some(ConnectionColor::Rose)
                    });
                let bucket_updated = matches!(
                    this.connection_panels.get(&minio_id).map(|tab| &tab.panel),
                    Some(OpenPanel::Bucket(panel))
                        if panel.read(cx).profile().color == Some(ConnectionColor::Teal)
                );
                saved && sql_updated && bucket_updated
            })
        });
        for _ in 0..20 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            counters.connects(),
            connects_before,
            "editing only the color must never reconnect"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| {
                let manager = this.connections.read(cx);
                (manager.status(postgres_id), manager.status(minio_id))
            }),
            (ConnectionStatus::Ready, ConnectionStatus::Ready)
        );
    }

    #[gpui_kit::test]
    fn new_connection_action_opens_the_service_picker_before_the_connection_form(
        cx: &mut TestAppContext,
    ) {
        let profile = test_profile("local");
        let (_workspace, vcx) = build_workspace(cx, vec![profile]);

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            window.dispatch_action(Box::new(NewConnection), cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        assert!(
            vcx.debug_bounds("service-picker-dialog").is_some(),
            "Ctrl+N opens the service picker first"
        );
        assert!(
            vcx.debug_bounds("connection-dialog").is_none(),
            "the connection form must wait until a service is chosen"
        );

        vcx.simulate_keystrokes("down");
        vcx.run_until_parked();
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        assert!(
            vcx.debug_bounds("connection-dialog").is_some(),
            "choosing a service opens the service-specific connection form"
        );
        assert!(
            vcx.debug_bounds("connection-dialog-title-mssql").is_some(),
            "arrow down + Enter chose MSSQL before opening the form"
        );
    }

    #[gpui_kit::test]
    fn service_picker_import_action_opens_the_dbeaver_dialog(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let (_workspace, vcx) = build_workspace(cx, vec![profile]);

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            window.dispatch_action(Box::new(NewConnection), cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        assert!(
            vcx.debug_bounds("service-picker-dialog").is_some(),
            "Ctrl+N opens the service picker"
        );
        assert!(
            vcx.debug_bounds("service-picker-import-dbeaver").is_some(),
            "the service picker footer offers the DBeaver import"
        );

        vcx.update(|window, cx| {
            window.click("service-picker-import-dbeaver", cx);
        });
        vcx.run_until_parked();
        for _ in 0..3 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }

        assert!(
            vcx.debug_bounds("dbeaver-import-dialog").is_some(),
            "choosing Import from DBeaver opens the DBeaver import dialog"
        );
    }

    #[gpui_kit::test]
    fn explorer_import_event_opens_the_dbeaver_dialog(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        emit_explorer_event(&workspace, vcx, ExplorerEvent::ImportFromDbeaver);
        for _ in 0..3 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }
        assert!(
            vcx.debug_bounds("dbeaver-import-dialog").is_some(),
            "the explorer menu event opens the DBeaver import dialog"
        );
    }

    #[gpui_kit::test]
    fn explorer_open_role_event_opens_the_role_dialog(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let profile_id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenRole {
                connection_id: profile_id,
                role: None,
            },
        );
        for _ in 0..3 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }
        assert!(
            vcx.debug_bounds("role-dialog").is_some(),
            "the explorer OpenRole event opens the role dialog"
        );
    }

    #[gpui_kit::test]
    fn explorer_inspect_principal_event_opens_the_principal_dialog(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let profile_id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::InspectPrincipal {
                connection_id: profile_id,
                database: None,
                kind: AdminObjectKind::ServerPrincipals,
                principal: PrincipalInfo {
                    name: "sa".to_string(),
                    type_code: "S".to_string(),
                    type_desc: "SQL_LOGIN".to_string(),
                    is_role: false,
                    is_fixed: false,
                    is_disabled: false,
                    default_database: Some("master".to_string()),
                    default_schema: None,
                    login_name: Some("sa".to_string()),
                    owner: None,
                },
            },
        );
        for _ in 0..3 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }
        assert!(
            vcx.debug_bounds("principal-dialog").is_some(),
            "the explorer InspectPrincipal event opens the principal inspector"
        );
    }

    #[gpui_kit::test]
    fn dbeaver_import_connections_persists_profiles_and_secrets(cx: &mut TestAppContext) {
        let store = Arc::new(InMemoryProfileStore::new());
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets_for_service = secrets.clone();
            let profiles = Arc::new(ProfileService::new(store.clone(), secrets_for_service));
            let providers = ProviderRegistry::new();
            providers.register(Arc::new(TestSqlFactory {
                counters: Arc::new(SqlCounters::default()),
            }));
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles,
                secrets: secrets.clone(),
                providers: Arc::new(providers),
                ai: Arc::new(crate::test_support::TestAiAssistant::new()),
                startup_warning: None,
                ssh_host_keys: AppServices::noop_ssh_host_keys(),
            });
        });
        cx.executor().allow_parking();
        let (workspace, vcx) = add_workspace_window(cx);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| this.profiles.read(cx).loaded)
        });

        let pg_id = Uuid::new_v4();
        let mut postgres = ConnectionProfile::new(
            "Imported PG",
            ServiceKind::Postgres,
            Environment::Dev,
            "pg.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(pg_id),
            },
        );
        postgres.id = pg_id;
        postgres.database = Some("app".to_string());

        let windows_id = Uuid::new_v4();
        let mut windows = ConnectionProfile::new(
            "Windows SQL",
            ServiceKind::Mssql,
            Environment::Prod,
            "sql.internal",
            AuthMethod::WindowsAuth,
        );
        windows.id = windows_id;

        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.import_connections(
                    vec![
                        (postgres.clone(), Some("pg-pass".to_string())),
                        (windows.clone(), None),
                    ],
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let model = this.profiles.read(cx);
                model.profiles.len() == 2
                    && model.profiles.iter().any(|p| p.id == pg_id)
                    && model.profiles.iter().any(|p| p.id == windows_id)
                    && model.last_status.as_ref().is_some_and(|status| {
                        !status.is_error && status.text == "Imported 2 connections from DBeaver"
                    })
            })
        });

        let stored = store.load_all().expect("imported profiles are persisted");
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().any(|profile| profile.id == pg_id));
        assert!(stored.iter().any(|profile| profile.id == windows_id));
        assert_eq!(
            secrets
                .get(&SecretKey::for_profile(pg_id))
                .expect("read imported secret"),
            Some("pg-pass".to_string())
        );
        assert_eq!(
            secrets
                .get(&SecretKey::for_profile(windows_id))
                .expect("read windows auth secret"),
            None
        );
        let serialized = serde_json::to_string(&stored).expect("serialize profiles");
        assert!(
            !serialized.contains("pg-pass"),
            "plaintext secrets must never be written into the profile store"
        );
    }

    #[gpui_kit::test]
    fn dbeaver_import_connections_continues_after_invalid_entry(cx: &mut TestAppContext) {
        let store = Arc::new(InMemoryProfileStore::new());
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets_for_service = secrets.clone();
            let profiles = Arc::new(ProfileService::new(store.clone(), secrets_for_service));
            let providers = ProviderRegistry::new();
            providers.register(Arc::new(TestSqlFactory {
                counters: Arc::new(SqlCounters::default()),
            }));
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles,
                secrets: secrets.clone(),
                providers: Arc::new(providers),
                ai: Arc::new(crate::test_support::TestAiAssistant::new()),
                startup_warning: None,
                ssh_host_keys: AppServices::noop_ssh_host_keys(),
            });
        });
        cx.executor().allow_parking();
        let (workspace, vcx) = add_workspace_window(cx);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| this.profiles.read(cx).loaded)
        });

        let valid_id = Uuid::new_v4();
        let mut valid = ConnectionProfile::new(
            "Imported PG",
            ServiceKind::Postgres,
            Environment::Dev,
            "pg.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(valid_id),
            },
        );
        valid.id = valid_id;

        let invalid_id = Uuid::new_v4();
        let mut invalid = ConnectionProfile::new(
            "Blank Username",
            ServiceKind::Postgres,
            Environment::Dev,
            "pg2.internal",
            AuthMethod::Credentials {
                username: String::new(),
                secret_key: SecretKey::for_profile(invalid_id),
            },
        );
        invalid.id = invalid_id;

        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.import_connections(
                    vec![
                        (invalid.clone(), Some("should-not-save".to_string())),
                        (valid.clone(), Some("pg-pass".to_string())),
                    ],
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let model = this.profiles.read(cx);
                model.profiles.len() == 1
                    && model.profiles[0].id == valid_id
                    && model.last_status.as_ref().is_some_and(|status| {
                        status.is_error
                            && status.text.contains("Imported 1 from DBeaver (1 failed:")
                            && status.text.contains("Blank Username")
                    })
            })
        });

        let stored = store.load_all().expect("imported profiles are persisted");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, valid_id);
        assert_eq!(
            secrets
                .get(&SecretKey::for_profile(valid_id))
                .expect("read imported secret"),
            Some("pg-pass".to_string())
        );
        assert_eq!(
            secrets
                .get(&SecretKey::for_profile(invalid_id))
                .expect("invalid entry must not write a secret"),
            None
        );
    }

    #[gpui_kit::test]
    fn service_picker_offers_and_opens_the_datagrip_dialog(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let (_workspace, vcx) = build_workspace(cx, vec![profile]);

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            window.dispatch_action(Box::new(NewConnection), cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        assert!(
            vcx.debug_bounds("service-picker-dialog").is_some(),
            "Ctrl+N opens the service picker"
        );
        assert!(
            vcx.debug_bounds("service-picker-import-dbeaver").is_some(),
            "the service picker footer keeps the DBeaver import"
        );
        assert!(
            vcx.debug_bounds("service-picker-import-datagrip").is_some(),
            "the service picker footer offers the DataGrip import"
        );

        vcx.update(|window, cx| {
            window.click("service-picker-import-datagrip", cx);
        });
        for _ in 0..3 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }

        assert!(
            vcx.debug_bounds("datagrip-import-dialog").is_some(),
            "choosing Import from DataGrip opens the DataGrip import dialog"
        );
    }

    #[gpui_kit::test]
    fn explorer_import_event_opens_the_datagrip_dialog(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        emit_explorer_event(&workspace, vcx, ExplorerEvent::ImportFromDataGrip);
        for _ in 0..3 {
            vcx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            vcx.run_until_parked();
        }
        assert!(
            vcx.debug_bounds("datagrip-import-dialog").is_some(),
            "the explorer menu event opens the DataGrip import dialog"
        );
    }

    #[gpui_kit::test]
    fn datagrip_import_connections_persists_profiles_and_reports_source(cx: &mut TestAppContext) {
        let store = Arc::new(InMemoryProfileStore::new());
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets_for_service = secrets.clone();
            let profiles = Arc::new(ProfileService::new(store.clone(), secrets_for_service));
            let providers = ProviderRegistry::new();
            providers.register(Arc::new(TestSqlFactory {
                counters: Arc::new(SqlCounters::default()),
            }));
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles,
                secrets: secrets.clone(),
                providers: Arc::new(providers),
                ai: Arc::new(crate::test_support::TestAiAssistant::new()),
                startup_warning: None,
                ssh_host_keys: AppServices::noop_ssh_host_keys(),
            });
        });
        cx.executor().allow_parking();
        let (workspace, vcx) = add_workspace_window(cx);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| this.profiles.read(cx).loaded)
        });

        let pg_id = Uuid::new_v4();
        let mut postgres = ConnectionProfile::new(
            "Imported PG",
            ServiceKind::Postgres,
            Environment::Dev,
            "pg.internal",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: SecretKey::for_profile(pg_id),
            },
        );
        postgres.id = pg_id;
        postgres.database = Some("app".to_string());
        postgres.color = Some(ConnectionColor::Rose);

        let windows_id = Uuid::new_v4();
        let mut windows = ConnectionProfile::new(
            "Windows SQL",
            ServiceKind::Mssql,
            Environment::Prod,
            "sql.internal",
            AuthMethod::WindowsAuth,
        );
        windows.id = windows_id;

        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.import_connections_from(
                    vec![(postgres.clone(), None), (windows.clone(), None)],
                    "DataGrip",
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let model = this.profiles.read(cx);
                model.profiles.len() == 2
                    && model.profiles.iter().any(|p| p.id == pg_id)
                    && model.profiles.iter().any(|p| p.id == windows_id)
                    && model.last_status.as_ref().is_some_and(|status| {
                        !status.is_error && status.text == "Imported 2 connections from DataGrip"
                    })
            })
        });

        let stored = store.load_all().expect("imported profiles are persisted");
        assert_eq!(stored.len(), 2);
        assert!(stored.iter().any(|profile| profile.id == pg_id));
        assert!(stored.iter().any(|profile| profile.id == windows_id));
        assert_eq!(
            secrets
                .get(&SecretKey::for_profile(pg_id))
                .expect("read imported secret"),
            None,
            "DataGrip imports never carry a password"
        );
        assert_eq!(
            secrets
                .get(&SecretKey::for_profile(windows_id))
                .expect("read windows auth secret"),
            None
        );
    }

    fn test_profile(name: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            name,
            ServiceKind::Postgres,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile.database = Some("postgres".to_string());
        profile
    }

    fn test_minio_profile(name: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            name,
            ServiceKind::Minio,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "minio".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "minio".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile
    }

    fn test_service_profile(
        name: &str,
        kind: ServiceKind,
        environment: Environment,
    ) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            name,
            kind,
            environment,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile
    }

    fn test_kube_profile(
        name: &str,
        environment: Environment,
        read_only: bool,
    ) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            name,
            ServiceKind::Kubernetes,
            environment,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "prod-cluster".to_string(),
            },
        );
        profile.database = Some("payments".to_string());
        profile.read_only = read_only;
        profile
    }

    fn install_terminal_services(
        vcx: &mut VisualTestContext,
        backend: Arc<dyn TerminalBackend>,
        launcher: Arc<dyn ExternalTerminalLauncher>,
    ) {
        vcx.update(|_, cx| {
            cx.set_global(TerminalServices { backend, launcher });
        });
    }

    fn click_debug_id(vcx: &mut VisualTestContext, id: &'static str) {
        vcx.update(|window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        });
        vcx.run_until_parked();
    }

    fn save_profile_from_model(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        profile: ConnectionProfile,
    ) {
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles
                    .update(cx, |model, cx| model.save(profile, None, cx).detach());
            });
        });
        vcx.run_until_parked();
    }

    #[derive(Default)]
    struct RecordingHostKeyStore {
        trusted: Mutex<Vec<SshHostKey>>,
        failure: Mutex<Option<String>>,
    }

    impl RecordingHostKeyStore {
        fn trusted(&self) -> Vec<SshHostKey> {
            self.trusted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl SshHostKeyStore for RecordingHostKeyStore {
        fn trust(&self, key: &SshHostKey) -> CoreResult<()> {
            let mut failure = self
                .failure
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(message) = failure.take() {
                return Err(CoreError::Internal(message));
            }
            drop(failure);
            self.trusted
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(key.clone());
            Ok(())
        }
    }

    fn install_recording_host_keys(vcx: &mut VisualTestContext) -> Arc<RecordingHostKeyStore> {
        let store = Arc::new(RecordingHostKeyStore::default());
        vcx.update(|_, cx| {
            let services = AppServices::global(cx);
            cx.set_global(AppServices {
                profiles: services.profiles.clone(),
                secrets: services.secrets.clone(),
                providers: services.providers.clone(),
                ai: services.ai.clone(),
                startup_warning: services.startup_warning.clone(),
                ssh_host_keys: store.clone(),
            });
        });
        store
    }

    fn test_host_key(host: &str, fingerprint: &str) -> SshHostKey {
        SshHostKey {
            host: host.to_string(),
            port: 2222,
            algorithm: "ssh-ed25519".to_string(),
            fingerprint_sha256: fingerprint.to_string(),
            public_key_openssh: "ssh-ed25519 AAAA".to_string(),
        }
    }

    fn emit_host_key_unknown(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        profile_id: Uuid,
        host_key: SshHostKey,
    ) {
        emit_host_key_unknown_for(workspace, vcx, profile_id, None, host_key);
    }

    fn emit_host_key_unknown_for(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        profile_id: Uuid,
        database: Option<String>,
        host_key: SshHostKey,
    ) {
        let connections = workspace.read_with(vcx, |this, _| this.connections.clone());
        vcx.update(|_, cx| {
            connections.update(cx, |_, cx| {
                cx.emit(ConnectionEvent::HostKeyUnknown {
                    profile_id,
                    database,
                    host_key,
                });
            });
        });
        vcx.run_until_parked();
    }

    #[derive(Default)]
    struct SqlCounters {
        connects: AtomicUsize,
        executes: AtomicUsize,
        diagram_loads: AtomicUsize,
    }

    impl SqlCounters {
        fn connects(&self) -> usize {
            self.connects.load(Ordering::SeqCst)
        }

        fn executes(&self) -> usize {
            self.executes.load(Ordering::SeqCst)
        }

        fn diagram_loads(&self) -> usize {
            self.diagram_loads.load(Ordering::SeqCst)
        }
    }

    fn sample_diagram_schema() -> DiagramSchema {
        let column = |name: &str, is_pk: bool, is_fk: bool| DiagramColumn {
            name: name.to_string(),
            sql_type: "bigint".to_string(),
            is_pk,
            is_fk,
            nullable: !is_pk,
        };
        DiagramSchema {
            tables: vec![
                DiagramTable {
                    id: TableId {
                        schema: "public".to_string(),
                        name: "users".to_string(),
                    },
                    columns: vec![column("id", true, false), column("email", false, false)],
                },
                DiagramTable {
                    id: TableId {
                        schema: "public".to_string(),
                        name: "orders".to_string(),
                    },
                    columns: vec![column("id", true, false), column("user_id", false, true)],
                },
            ],
            relations: vec![DiagramRelation {
                name: "fk_orders_users".to_string(),
                from_table: TableId {
                    schema: "public".to_string(),
                    name: "orders".to_string(),
                },
                from_columns: vec!["user_id".to_string()],
                to_table: TableId {
                    schema: "public".to_string(),
                    name: "users".to_string(),
                },
                to_columns: vec!["id".to_string()],
            }],
            truncated: false,
        }
    }

    struct TestSqlProvider {
        profile: ConnectionProfile,
        counters: Arc<SqlCounters>,
    }

    #[async_trait]
    impl ConnectionProvider for TestSqlProvider {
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
    }

    #[async_trait]
    impl SqlProvider for TestSqlProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["postgres".to_string(), "analytics".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(vec![TableRef {
                schema: Some("public".to_string()),
                name: "characters".to_string(),
                kind: "table".to_string(),

                row_estimate: None,
            }])
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            self.counters.executes.fetch_add(1, Ordering::SeqCst);
            Ok(TabularResult::empty())
        }

        async fn load_diagram(&self, _scope: DiagramScope) -> CoreResult<DiagramSchema> {
            self.counters.diagram_loads.fetch_add(1, Ordering::SeqCst);
            Ok(sample_diagram_schema())
        }

        async fn get_routine_definition(&self, routine: &RoutineRef) -> CoreResult<String> {
            if routine.name == "missing_routine" {
                return Err(CoreError::Query(
                    "Routine not found: public.missing_routine\nRefresh the explorer".to_string(),
                ));
            }
            Ok(format!(
                "CREATE FUNCTION {}.{}() RETURNS integer LANGUAGE sql AS $$ SELECT 1 $$;",
                routine.schema.as_deref().unwrap_or("public"),
                routine.name
            ))
        }
    }

    struct TestSqlFactory {
        counters: Arc<SqlCounters>,
    }

    #[async_trait]
    impl ProviderFactory for TestSqlFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            self.counters.connects.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(TestSqlProvider {
                profile: profile.clone(),
                counters: self.counters.clone(),
            }))
        }
    }

    struct TestMinioProvider {
        profile: ConnectionProfile,
    }

    #[async_trait]
    impl ConnectionProvider for TestMinioProvider {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Minio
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

        fn as_object(self: Arc<Self>) -> Option<Arc<dyn ObjectStorageProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl ObjectStorageProvider for TestMinioProvider {
        async fn list_buckets(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["photos".to_string(), "archive".to_string()])
        }

        async fn list_objects(
            &self,
            _bucket: &str,
            _prefix: Option<&str>,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> CoreResult<(Vec<ObjectEntry>, Option<String>)> {
            Ok((Vec::new(), None))
        }

        async fn get_object(
            &self,
            _bucket: &str,
            _key: &str,
            _max_bytes: Option<u64>,
        ) -> CoreResult<ObjectData> {
            Err(CoreError::Unsupported("test stub"))
        }

        async fn put_object(
            &self,
            _bucket: &str,
            _key: &str,
            _bytes: Vec<u8>,
            _content_type: Option<&str>,
        ) -> CoreResult<()> {
            Ok(())
        }

        async fn delete_object(&self, _bucket: &str, _key: &str) -> CoreResult<()> {
            Ok(())
        }
    }

    struct TestMinioFactory;

    #[async_trait]
    impl ProviderFactory for TestMinioFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Minio
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(TestMinioProvider {
                profile: profile.clone(),
            }))
        }
    }

    struct TestMongoProvider {
        profile: ConnectionProfile,
    }

    #[async_trait]
    impl ConnectionProvider for TestMongoProvider {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::MongoDb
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

        fn as_document(self: Arc<Self>) -> Option<Arc<dyn DocumentProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl DocumentProvider for TestMongoProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["shop".to_string(), "analytics".to_string()])
        }

        async fn list_collections(&self, _database: &str) -> CoreResult<Vec<CollectionRef>> {
            Ok(vec![
                CollectionRef {
                    name: "orders".to_string(),
                    collection_type: CollectionType::Collection,
                    doc_count_estimate: Some(12_430),
                },
                CollectionRef {
                    name: "customers".to_string(),
                    collection_type: CollectionType::Collection,
                    doc_count_estimate: Some(42),
                },
                CollectionRef {
                    name: "active_orders".to_string(),
                    collection_type: CollectionType::View,
                    doc_count_estimate: None,
                },
            ])
        }

        async fn list_indexes(
            &self,
            _database: &str,
            _collection: &str,
        ) -> CoreResult<Vec<CollectionIndexInfo>> {
            Ok(Vec::new())
        }

        async fn find_documents(&self, _request: DocumentFindRequest) -> CoreResult<DocumentPage> {
            Ok(DocumentPage {
                documents: vec![DocumentRow {
                    canonical: r#"{"_id":{"$oid":"64b000000000000000000001"},"name":"Ayla"}"#
                        .to_string(),
                    relaxed: r#"{"_id":{"$oid":"64b000000000000000000001"},"name":"Ayla"}"#
                        .to_string(),
                    id: Some(r#"{"$oid":"64b000000000000000000001"}"#.to_string()),
                }],
                has_more: false,
                total: Some(1),
                total_is_estimate: false,
                elapsed_ms: 1,
            })
        }

        async fn aggregate(&self, _request: DocumentAggregateRequest) -> CoreResult<DocumentPage> {
            Ok(DocumentPage {
                documents: Vec::new(),
                has_more: false,
                total: None,
                total_is_estimate: false,
                elapsed_ms: 1,
            })
        }

        async fn insert_document(
            &self,
            _database: &str,
            _collection: &str,
            _doc_json: &str,
        ) -> CoreResult<String> {
            Ok(r#"{"$oid":"64b000000000000000000009"}"#.to_string())
        }

        async fn replace_document(
            &self,
            _database: &str,
            _collection: &str,
            _id_ejson: &str,
            _doc_json: &str,
        ) -> CoreResult<()> {
            Ok(())
        }

        async fn delete_document(
            &self,
            _database: &str,
            _collection: &str,
            _id_ejson: &str,
        ) -> CoreResult<bool> {
            Ok(true)
        }
    }

    struct TestMongoFactory;

    #[async_trait]
    impl ProviderFactory for TestMongoFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::MongoDb
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(TestMongoProvider {
                profile: profile.clone(),
            }))
        }
    }

    struct TestQueueProvider {
        profile: ConnectionProfile,
    }

    #[async_trait]
    impl ConnectionProvider for TestQueueProvider {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::RabbitMq
        }

        fn read_only(&self) -> bool {
            true
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl QueueProvider for TestQueueProvider {
        async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["/".to_string()])
        }

        async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
            Ok(vec![QueueInfo {
                name: "orders".to_string(),
                vhost: vhost.to_string(),
                state: "running".to_string(),
                durable: true,
                messages_ready: 12,
                messages_unacked: 0,
                consumers: 0,
                publish_rate: None,
                deliver_rate: None,
                queue_type: None,
            }])
        }

        async fn list_exchanges(&self, _vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
            Ok(Vec::new())
        }

        async fn peek_messages(
            &self,
            _vhost: &str,
            _queue: &str,
            _count: usize,
        ) -> CoreResult<Vec<PeekedMessage>> {
            Ok(Vec::new())
        }

        async fn publish_message(
            &self,
            _vhost: &str,
            _exchange: &str,
            _request: PublishRequest,
        ) -> CoreResult<PublishOutcome> {
            Ok(PublishOutcome { routed: true })
        }
    }

    struct TestQueueFactory;

    #[async_trait]
    impl ProviderFactory for TestQueueFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::RabbitMq
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(TestQueueProvider {
                profile: profile.clone(),
            }))
        }
    }

    struct TestCiCdProvider {
        profile: ConnectionProfile,
    }

    #[async_trait]
    impl ConnectionProvider for TestCiCdProvider {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Jenkins
        }

        fn read_only(&self) -> bool {
            true
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_cicd(self: Arc<Self>) -> Option<Arc<dyn CiCdProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl CiCdProvider for TestCiCdProvider {
        async fn list_jobs(&self, _folder: Option<&str>) -> CoreResult<Vec<JobSummary>> {
            Ok(vec![JobSummary {
                name: "deploy".to_string(),
                full_name: "deploy".to_string(),
                is_folder: false,
                status: BuildStatus::Failure,
                last_build: Some(7),
            }])
        }

        async fn list_builds(
            &self,
            _job_path: &str,
            _limit: usize,
        ) -> CoreResult<Vec<BuildSummary>> {
            Ok(vec![BuildSummary {
                number: 7,
                status: BuildStatus::Failure,
                building: false,
                timestamp_ms: Some(1_700_000_000_000),
                duration_ms: Some(12_000),
                display_name: Some("#7".to_string()),
            }])
        }

        async fn trigger_build(&self, _job_path: &str) -> CoreResult<TriggerOutcome> {
            Ok(TriggerOutcome { queue_url: None })
        }
    }

    struct TestCiCdFactory;

    #[async_trait]
    impl ProviderFactory for TestCiCdFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Jenkins
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(TestCiCdProvider {
                profile: profile.clone(),
            }))
        }
    }

    struct TestKubeProvider {
        profile: ConnectionProfile,
    }

    #[async_trait]
    impl ConnectionProvider for TestKubeProvider {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Kubernetes
        }

        fn read_only(&self) -> bool {
            true
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl ResourceProvider for TestKubeProvider {
        fn root_kinds(&self) -> &[ResourceKind] {
            &[ResourceKind::Pod]
        }

        fn child_kinds(&self, _parent: &ResourceKind) -> &[ResourceKind] {
            &[]
        }

        async fn list(
            &self,
            _kind: &ResourceKind,
            _namespace: Option<&str>,
        ) -> CoreResult<Vec<ResourceSummary>> {
            Ok(Vec::new())
        }

        async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
            Ok(ResourceDetail {
                yaml: format!("kind: Pod\nmetadata:\n  name: {}\n", reference.name),
                describe: format!("Name: {}\nStatus: CrashLoopBackOff\n", reference.name),
            })
        }
    }

    struct TestKubeFactory;

    #[async_trait]
    impl ProviderFactory for TestKubeFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Kubernetes
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(TestKubeProvider {
                profile: profile.clone(),
            }))
        }

        fn shell_context(
            &self,
            profile: &ConnectionProfile,
            _secrets: &dyn SecretStore,
            namespace: Option<&str>,
        ) -> CoreResult<ShellContext> {
            let namespace = namespace
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| profile.database.clone())
                .unwrap_or_else(|| "default".to_string());
            let context = match &profile.auth {
                AuthMethod::Kubeconfig { context, .. } => context.clone(),
                _ => "test-context".to_string(),
            };
            Ok(ShellContext {
                kubeconfig: format!(
                    "{{\"profile\":\"{}\",\"context\":\"{}\",\"namespace\":\"{}\",\"environment\":\"{:?}\"}}",
                    profile.name, context, namespace, profile.environment
                ),
                context,
                namespace,
                warnings: Vec::new(),
            })
        }
    }

    /// Backend wrapping the scripted backend with spawn/shutdown counters and a configurable
    /// `simulated()` flag.
    struct TrackingBackend {
        inner: Arc<kestrel_terminal::ScriptedBackend>,
        spawns: Arc<AtomicUsize>,
        shutdowns: Arc<AtomicUsize>,
        captured: Arc<Mutex<Vec<CapturedShell>>>,
        simulated: bool,
    }

    #[derive(Debug, Clone)]
    struct CapturedShell {
        title: String,
        kubeconfig: Option<String>,
        env: Vec<(String, String)>,
    }

    impl TrackingBackend {
        fn new(simulated: bool) -> (Arc<Self>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let spawns = Arc::new(AtomicUsize::new(0));
            let shutdowns = Arc::new(AtomicUsize::new(0));
            (
                Arc::new(Self {
                    inner: Arc::new(kestrel_terminal::ScriptedBackend::new()),
                    spawns: spawns.clone(),
                    shutdowns: shutdowns.clone(),
                    captured: Arc::new(Mutex::new(Vec::new())),
                    simulated,
                }),
                spawns,
                shutdowns,
            )
        }

        fn captured(&self) -> Vec<CapturedShell> {
            self.captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    struct TrackingSession {
        inner: Box<dyn TerminalSession>,
        shutdowns: Arc<AtomicUsize>,
    }

    impl TerminalSession for TrackingSession {
        fn term(&self) -> TermHandle {
            self.inner.term()
        }

        fn write(&self, data: &[u8]) -> CoreResult<()> {
            self.inner.write(data)
        }

        fn resize(&self, size: TerminalSize) -> CoreResult<()> {
            self.inner.resize(size)
        }

        fn shutdown(&self) -> CoreResult<()> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            self.inner.shutdown()
        }
    }

    impl TerminalBackend for TrackingBackend {
        fn simulated(&self) -> bool {
            self.simulated
        }

        fn spawn(
            &self,
            spec: ShellSpec,
            size: TerminalSize,
            events: EventSink,
        ) -> CoreResult<Box<dyn TerminalSession>> {
            self.spawns.fetch_add(1, Ordering::SeqCst);
            let kubeconfig = spec
                .env
                .iter()
                .find(|(key, _)| key == "KUBECONFIG")
                .and_then(|(_, path)| std::fs::read_to_string(path).ok());
            self.captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(CapturedShell {
                    title: spec.title.clone(),
                    kubeconfig,
                    env: spec.env.clone(),
                });
            let inner = self.inner.spawn(spec, size, events)?;
            Ok(Box::new(TrackingSession {
                inner,
                shutdowns: self.shutdowns.clone(),
            }))
        }
    }

    struct NoopLauncher;

    impl ExternalTerminalLauncher for NoopLauncher {
        fn launch(&self, prepared: &PreparedShell) -> CoreResult<()> {
            let _ = prepared;
            Ok(())
        }
    }

    struct CountingLauncher {
        launches: Arc<AtomicUsize>,
    }

    impl ExternalTerminalLauncher for CountingLauncher {
        fn launch(&self, prepared: &PreparedShell) -> CoreResult<()> {
            self.launches.fetch_add(1, Ordering::SeqCst);
            let _ = kestrel_terminal::remove_session_dir(&prepared.session_dir);
            Ok(())
        }
    }

    struct GatedProfileStore {
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl ProfileStore for GatedProfileStore {
        fn load_all(&self) -> CoreResult<Vec<ConnectionProfile>> {
            let (lock, cvar) = &*self.gate;
            let mut released = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*released {
                released = cvar
                    .wait(released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            Err(CoreError::Internal(
                "profile store unavailable in test".to_string(),
            ))
        }

        fn upsert(&self, _profile: ConnectionProfile) -> CoreResult<()> {
            Ok(())
        }

        fn remove(&self, _id: Uuid) -> CoreResult<()> {
            Ok(())
        }
    }

    fn release_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
        let (lock, cvar) = &**gate;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        cvar.notify_all();
    }

    struct ReleaseGateOnDrop(Arc<(Mutex<bool>, Condvar)>);

    impl Drop for ReleaseGateOnDrop {
        fn drop(&mut self) {
            release_gate(&self.0);
        }
    }

    fn install_test_services(
        cx: &mut TestAppContext,
        profile_store: Arc<dyn ProfileStore>,
        session_store: Option<Arc<SessionStore>>,
        counters: Arc<SqlCounters>,
    ) {
        install_test_services_with_ai(
            cx,
            profile_store,
            session_store,
            counters,
            Arc::new(crate::test_support::TestAiAssistant::new()),
        );
    }

    fn install_test_services_with_ai(
        cx: &mut TestAppContext,
        profile_store: Arc<dyn ProfileStore>,
        session_store: Option<Arc<SessionStore>>,
        counters: Arc<SqlCounters>,
        ai: Arc<dyn AiAssistant>,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
            let profiles = Arc::new(ProfileService::new(profile_store, secrets.clone()));
            let providers = ProviderRegistry::new();
            providers.register(Arc::new(TestSqlFactory { counters }));
            providers.register(Arc::new(TestMinioFactory));
            providers.register(Arc::new(TestMongoFactory));
            providers.register(Arc::new(TestQueueFactory));
            providers.register(Arc::new(TestCiCdFactory));
            providers.register(Arc::new(TestKubeFactory));
            cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
            cx.set_global(AppServices {
                profiles,
                secrets,
                providers: Arc::new(providers),
                ai,
                startup_warning: None,
                ssh_host_keys: AppServices::noop_ssh_host_keys(),
            });
            if let Some(store) = session_store {
                cx.set_global(SharedSessionStore(store));
            } else if cx.has_global::<SharedSessionStore>() {
                cx.remove_global::<SharedSessionStore>();
            }
        });
        cx.executor().allow_parking();
    }

    fn add_workspace_window(
        cx: &mut TestAppContext,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        let captured: Rc<RefCell<Option<Entity<WorkspaceView>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let workspace = cx.new(|cx| WorkspaceView::new(window, cx));
            *capture.borrow_mut() = Some(workspace.clone());
            Root::new(workspace, window, cx)
        });
        let workspace = captured
            .borrow_mut()
            .take()
            .expect("the window builds the workspace");
        (workspace, vcx)
    }

    /// Builds the workspace in a headless window with `profiles` already in the profile store.
    fn build_workspace_with(
        cx: &mut TestAppContext,
        profiles: Vec<ConnectionProfile>,
        session_store: Option<Arc<SessionStore>>,
        counters: Arc<SqlCounters>,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        build_workspace_with_ai(
            cx,
            profiles,
            session_store,
            counters,
            Arc::new(crate::test_support::TestAiAssistant::new()),
        )
    }

    fn build_workspace_with_ai(
        cx: &mut TestAppContext,
        profiles: Vec<ConnectionProfile>,
        session_store: Option<Arc<SessionStore>>,
        counters: Arc<SqlCounters>,
        ai: Arc<dyn AiAssistant>,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        let expected_profiles = profiles.len();
        let store = Arc::new(InMemoryProfileStore::new());
        for profile in &profiles {
            store.upsert(profile.clone()).expect("store profile");
        }
        install_test_services_with_ai(cx, store, session_store, counters, ai);
        let (workspace, vcx) = add_workspace_window(cx);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let model = this.profiles.read(cx);
                model.loaded || model.load_error.is_some()
            })
        });
        assert_eq!(workspace_profiles_len(&workspace, vcx), expected_profiles);
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        (workspace, vcx)
    }

    fn build_workspace(
        cx: &mut TestAppContext,
        profiles: Vec<ConnectionProfile>,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        build_workspace_with(cx, profiles, None, Arc::new(SqlCounters::default()))
    }

    fn workspace_profiles_len(workspace: &Entity<WorkspaceView>, cx: &VisualTestContext) -> usize {
        workspace.read_with(cx, |this, cx| this.profiles.read(cx).profiles.len())
    }

    fn build_workspace_with_update_services(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
        services: UpdateServices,
    ) -> (Entity<WorkspaceView>, &mut VisualTestContext) {
        let store = Arc::new(InMemoryProfileStore::new());
        store.upsert(profile).expect("store profile");
        install_test_services(cx, store, None, Arc::new(SqlCounters::default()));
        cx.update(|cx| cx.set_global(services));
        let (workspace, vcx) = add_workspace_window(cx);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                let model = this.profiles.read(cx);
                model.loaded || model.load_error.is_some()
            })
        });
        vcx.update(|window, cx| {
            window.render_frame(cx);
        });
        (workspace, vcx)
    }

    fn prepare_ready_workspace_update(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        fake: &FakeUpdateService,
    ) {
        fake.set_check_result(Ok(Some(AvailableUpdate {
            version: "0.2.0".to_string(),
            release_url: "https://github.com/sequester0/kestrel/releases/tag/v0.2.0".to_string(),
            install: InstallMode::RestartInPlace,
        })));
        fake.set_download_result(Ok(StagedUpdate {
            version: "0.2.0".to_string(),
            path: PathBuf::from("/tmp/opencode/Kestrel-0.2.0"),
            install: InstallMode::RestartInPlace,
        }));
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.update_model
                    .update(cx, |model, cx| model.check_now(cx));
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                matches!(
                    this.update_model.read(cx).state(),
                    UpdateState::Available(_)
                )
            })
        });
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.update_model
                    .update(cx, |model, cx| model.start_download(cx));
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                matches!(
                    this.update_model.read(cx).state(),
                    UpdateState::Ready { .. }
                )
            })
        });
    }

    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
        assert!(ready(cx), "timed out waiting for the workspace condition");
    }

    fn emit_explorer_event(
        workspace: &Entity<WorkspaceView>,
        cx: &mut VisualTestContext,
        event: ExplorerEvent,
    ) {
        cx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.on_explorer_event(event, window, cx));
        });
        cx.run_until_parked();
    }

    fn open_new_console(
        workspace: &Entity<WorkspaceView>,
        cx: &mut VisualTestContext,
        connection_id: Uuid,
        database: Option<String>,
    ) {
        emit_explorer_event(
            workspace,
            cx,
            ExplorerEvent::NewConsole {
                connection_id,
                database,
            },
        );
    }

    fn console_titles(
        workspace: &Entity<WorkspaceView>,
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        workspace.read_with(cx, |this, cx| {
            let mut entries: Vec<_> = this.consoles.iter().collect();
            entries.sort_by_key(|entry| entry.ordinal);
            entries
                .into_iter()
                .map(|entry| entry.value.panel.read(cx).console_title())
                .collect()
        })
    }

    #[gpui_kit::test]
    fn closing_the_last_console_shows_welcome_and_keeps_shortcuts_reachable(
        cx: &mut TestAppContext,
    ) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        assert_eq!(workspace_profiles_len(&workspace, vcx), 1);

        open_new_console(&workspace, vcx, id, None);
        let panel_id = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(id)
                    .map(|entry| entry.value.panel_id)
            })
            .expect("the console tab opens");

        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.close_tab(panel_id, window, cx));
        });
        vcx.run_until_parked();

        assert!(
            workspace.read_with(vcx, |this, _| this.consoles.is_empty()),
            "closing the only console drops its registry entry"
        );
        assert!(
            workspace.read_with(vcx, |this, cx| {
                this.dock_area.read(cx).is_empty(DockPlacement::Center, cx)
            }),
            "closing the only console leaves the center dock empty so Welcome shows"
        );
        let focused = vcx.update(|window, cx| {
            workspace.read_with(cx, |this, _| this.focus_handle.is_focused(window))
        });
        assert!(
            focused,
            "the empty dock hands keyboard focus back to the workspace"
        );

        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            window.dispatch_action(Box::new(NewQueryConsole), cx);
        });
        vcx.run_until_parked();
        let status =
            workspace.read_with(vcx, |this, cx| this.profiles.read(cx).last_status.clone());
        assert_eq!(
            status.map(|message| message.text),
            Some("Select a PostgreSQL or MSSQL connection".to_string()),
            "NewQueryConsole still reaches the workspace while the empty dock is focused"
        );
    }

    #[cfg(target_os = "macos")]
    #[gpui_kit::test]
    fn full_screen_moves_the_title_to_the_left_edge(cx: &mut TestAppContext) {
        let (_workspace, vcx) = build_workspace(cx, vec![test_profile("local")]);
        render_workspace(vcx);
        let left = |vcx: &mut VisualTestContext| {
            vcx.debug_bounds("titlebar-toggle-sidebar")
                .expect("the sidebar button is painted")
                .left()
        };
        assert!(left(vcx) >= px(80.), "window buttons keep their room");

        vcx.update(|window, _| window.toggle_fullscreen());
        render_workspace(vcx);
        assert!(left(vcx) < px(20.));
    }

    #[gpui_kit::test]
    fn close_tab_action_closes_only_the_active_tab(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        open_new_console(&workspace, vcx, id, None);
        open_new_console(&workspace, vcx, id, None);
        render_workspace(vcx);
        let (tabs, active) = workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx));
        let active = active.expect("a console tab is active");
        assert_eq!(tabs.len(), 2);

        vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
        vcx.run_until_parked();
        let (tabs, _) = workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx));
        assert_eq!(tabs.len(), 1);
        assert!(!tabs.contains(&active));

        render_workspace(vcx);
        for _ in 0..2 {
            vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
            render_workspace(vcx);
        }
        let (tabs, _) = workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx));
        assert!(tabs.is_empty(), "closing with no tab left does nothing");
    }

    #[gpui_kit::test]
    fn reopen_closed_tab_restores_tabs_in_reverse_order_without_running_sql(
        cx: &mut TestAppContext,
    ) {
        let counters = Arc::new(SqlCounters::default());
        let postgres = test_profile("local");
        let minio = test_minio_profile("objects");
        let id = postgres.id;
        let (workspace, vcx) =
            build_workspace_with(cx, vec![postgres, minio], None, counters.clone());
        for sql in ["SELECT 1", "SELECT 2"] {
            open_new_console(&workspace, vcx, id, Some("analytics".to_string()));
            workspace.update_in(vcx, |this, window, cx| {
                let panel = this.consoles.most_recent(id).unwrap().value.panel.clone();
                panel.update(cx, |panel, cx| {
                    panel.set_editor_text(sql.to_string(), window, cx)
                });
            });
        }
        render_workspace(vcx);
        let tabs = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |this, cx| {
                let session = this.snapshot_session(cx);
                (session.tabs, session.active_tab)
            })
        };
        let (before, _) = tabs(vcx);
        assert_eq!(before.len(), 2);

        for _ in 0..2 {
            vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
            render_workspace(vcx);
        }
        assert!(tabs(vcx).0.is_empty());

        vcx.update(|window, cx| window.dispatch_action(Box::new(ReopenClosedTab), cx));
        render_workspace(vcx);
        assert_eq!(tabs(vcx), (vec![before[0].clone()], Some(0)));

        vcx.update(|window, cx| window.dispatch_action(Box::new(ReopenClosedTab), cx));
        render_workspace(vcx);
        assert_eq!(tabs(vcx), (before.clone(), Some(1)));

        vcx.update(|window, cx| window.dispatch_action(Box::new(ReopenClosedTab), cx));
        render_workspace(vcx);
        assert_eq!(tabs(vcx).0, before, "nothing is left to reopen");
        assert_eq!(counters.executes(), 0, "reopening must never execute SQL");
    }

    #[gpui_kit::test]
    fn close_tab_action_stays_in_the_focused_split_group(cx: &mut TestAppContext) {
        use super::panel_group;
        use gpui_kit::component::{Placement, dock::InsertTarget};

        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        for _ in 0..4 {
            open_new_console(&workspace, vcx, id, None);
        }
        render_workspace(vcx);
        let (tabs, _) = workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx));
        let [first, second, third, fourth] = tabs[..] else {
            panic!("four console tabs are open");
        };

        // Left group: first, second. Right group: third, fourth.
        workspace.update_in(vcx, |this, window, cx| {
            this.dock_area.update(cx, |area, cx| {
                let left = panel_group(area, first).unwrap();
                area.split_at(left, third, Placement::Right, window, cx);
                let target = InsertTarget::Tabs {
                    node: panel_group(area, third).unwrap(),
                    ix: None,
                    activate: true,
                };
                area.move_panel(fourth, target, window, cx);
            });
        });
        render_workspace(vcx);
        workspace.update_in(vcx, |this, window, cx| this.select_tab(3, window, cx));
        render_workspace(vcx);

        for remaining in [vec![first, second, third], vec![first, second]] {
            vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
            render_workspace(vcx);
            let (tabs, _) = workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx));
            assert_eq!(tabs, remaining);
        }
    }

    #[gpui_kit::test]
    fn a_second_tab_leaves_no_gap_under_the_tab_bar(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        let toolbar_top = |vcx: &mut VisualTestContext| {
            render_workspace(vcx);
            vcx.debug_bounds("sql-toolbar")
                .expect("the SQL toolbar is painted")
                .top()
        };
        open_new_console(&workspace, vcx, id, None);
        let single = toolbar_top(vcx);
        open_new_console(&workspace, vcx, id, None);
        assert_eq!(toolbar_top(vcx), single);
    }

    #[gpui_kit::test]
    fn number_shortcuts_select_tabs_by_position(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        for _ in 0..3 {
            open_new_console(&workspace, vcx, id, None);
        }
        render_workspace(vcx);

        let (tabs, _) = workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx));
        for (shortcut, expected) in [(0, 0), (1, 1), (8, 2), (0, 0), (5, 0)] {
            let keys = crate::shortcuts::SELECT_TAB[shortcut];
            vcx.update(|window, cx| window.press(keys, cx));
            render_workspace(vcx);
            let active =
                workspace.update_in(vcx, |this, window, cx| this.center_tabs(Some(window), cx).1);
            assert_eq!(active, Some(tabs[expected]), "{keys}");
        }
    }

    #[gpui_kit::test]
    fn reopen_closed_tab_skips_open_tabs_and_deleted_connections(cx: &mut TestAppContext) {
        let minio = test_minio_profile("objects");
        let id = minio.id;
        let (workspace, vcx) = build_workspace(cx, vec![minio]);
        let bucket = |connection_id| SavedTab::Bucket {
            connection_id,
            bucket: "photos".to_string(),
            prefix: "2024/".to_string(),
        };
        workspace.update_in(vcx, |this, window, cx| {
            this.closed_tabs = vec![bucket(id), bucket(id), bucket(Uuid::new_v4())];
            this.reopen_closed_tab(window, cx);
        });
        render_workspace(vcx);
        workspace.update_in(vcx, |this, window, cx| {
            assert_eq!(this.snapshot_session(cx).tabs, vec![bucket(id)]);
            assert_eq!(
                this.closed_tabs.len(),
                1,
                "the deleted connection was skipped"
            );
            this.reopen_closed_tab(window, cx);
            assert_eq!(this.snapshot_session(cx).tabs, vec![bucket(id)]);
            assert!(this.closed_tabs.is_empty());
        });
    }

    #[gpui_kit::test]
    fn sql_console_renders_editor_and_result_islands_with_a_canvas_gutter(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        render_workspace(vcx);

        let center = vcx
            .debug_bounds("center-island")
            .expect("the SQL editor island is painted");
        let result = vcx
            .debug_bounds("sql-result-island")
            .expect("the SQL result island is painted");
        let gap = (result.top() - center.bottom()).as_f32();
        assert!(
            (gap - 6.0).abs() <= 1.0,
            "the editor-to-result gutter must be ~6px, got {gap}px (editor {center:?}, result {result:?})"
        );
        assert!(
            (center.left() - result.left()).abs() <= px(1.)
                && (center.right() - result.right()).abs() <= px(1.),
            "the editor and result islands must align horizontally: editor {center:?}, result {result:?}"
        );
        assert!(
            vcx.debug_bounds("sql-result-pane").is_some(),
            "the result pane renders inside the result island"
        );
        assert!(
            result.size.height >= px(180.) && result.size.height <= px(240.),
            "the default result island height should be compact (~220px), got {:?}",
            result.size.height
        );
        assert!(
            vcx.debug_bounds("sql-editor-pane").is_none(),
            "the external result split replaces the standalone editor pane wrapper"
        );
    }

    /// Opens one console per connection and moves the second into its own group on the right.
    fn open_split_consoles(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        first: Uuid,
        second: Uuid,
    ) -> [(Entity<SqlPanel>, PanelId); 2] {
        let consoles = [first, second].map(|id| {
            open_new_console(workspace, vcx, id, None);
            render_workspace(vcx);
            workspace.read_with(vcx, |this, _| {
                let entry = this.consoles.most_recent(id).expect("console is open");
                (entry.value.panel.clone(), entry.value.panel_id)
            })
        });
        // Give the first console a taller result pane, so the painted island tells them apart.
        let split_state = consoles[0].0.read_with(vcx, |panel, _| panel.split_state());
        vcx.update(|window, cx| {
            split_state.update(cx, |state, cx| state.resize_panel(0, px(200.), window, cx));
        });
        split_beside(
            workspace,
            vcx,
            consoles[0].1,
            Placement::Right,
            consoles[1].1,
        );
        consoles
    }

    /// Moves `panel_id` into its own group next to the group holding `beside`.
    fn split_beside(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        beside: PanelId,
        placement: Placement,
        panel_id: PanelId,
    ) {
        vcx.update(|window, cx| {
            let dock_area = workspace.read(cx).dock_area.clone();
            dock_area.update(cx, |area, cx| {
                let group = panel_group(area, beside).expect("the panel is docked");
                area.split_at(group, panel_id, placement, window, cx);
            });
        });
        render_workspace(vcx);
    }

    /// Clicks into the left or right half of the split center.
    fn click_group(vcx: &mut VisualTestContext, right: bool) {
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island is painted");
        let mut position = center.center();
        let offset = center.size.width / 4.;
        position.x += if right { offset } else { -offset };
        vcx.simulate_click(position, gpui_kit::Modifiers::default());
        render_workspace(vcx);
    }

    /// Asserts that the painted result island belongs to `shown` and not to `other`.
    #[track_caller]
    fn assert_result_pane_of(
        vcx: &mut VisualTestContext,
        shown: &Entity<SqlPanel>,
        other: &Entity<SqlPanel>,
    ) {
        let island = vcx
            .debug_bounds("sql-result-pane")
            .expect("a SQL result pane is painted")
            .size
            .height;
        let [shown, other] = [shown, other]
            .map(|panel| panel.read_with(vcx, |panel, cx| panel.split_state().read(cx).sizes()[1]));
        assert!(
            (shown - other).abs() > px(20.),
            "the two consoles need distinct result heights, got {shown:?} and {other:?}"
        );
        assert!(
            (island - shown).abs() < px(10.),
            "expected the result pane that is {shown:?} tall, not {other:?}; painted {island:?}"
        );
    }

    #[gpui_kit::test]
    fn split_consoles_show_the_result_pane_of_the_group_in_use(cx: &mut TestAppContext) {
        let profiles = vec![test_profile("local"), test_profile("reports")];
        let ids = [profiles[0].id, profiles[1].id];
        let (workspace, vcx) = build_workspace(cx, profiles);
        let [(first, first_id), (second, second_id)] =
            open_split_consoles(&workspace, vcx, ids[0], ids[1]);

        click_group(vcx, false);
        assert_result_pane_of(vcx, &first, &second);

        click_group(vcx, true);
        assert_result_pane_of(vcx, &second, &first);
        let snapshot = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        assert_eq!(snapshot.active_tab, Some(1), "the tab in use is saved");
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.active_copilot_context(cx).1),
            Some(ids[1]),
            "Copilot follows the console in use"
        );

        // Selecting text in the right editor and releasing over the left one is not a click.
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island is painted");
        let offset = gpui_kit::point(center.size.width / 4., px(0.));
        let (left, right) = (center.center() - offset, center.center() + offset);
        vcx.update(|window, cx| window.drag(right, left, cx));
        render_workspace(vcx);
        assert_result_pane_of(vcx, &second, &first);

        // Buttons do not take focus, so a toolbar click has to switch the pane on its own.
        click_group(vcx, false);
        assert_result_pane_of(vcx, &first, &second);
        let run = vcx
            .debug_bounds("sql-run")
            .expect("the run button is painted")
            .center();
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island is painted")
            .center();
        assert!(run.x > center.x, "the button belongs to the right group");
        vcx.simulate_click(run, gpui_kit::Modifiers::default());
        render_workspace(vcx);
        assert_result_pane_of(vcx, &second, &first);

        // The click left the keyboard in the left editor. Other shortcuts keep the right group in
        // use, and running a query from the keyboard switches back.
        vcx.simulate_keystrokes("ctrl-shift-x");
        render_workspace(vcx);
        assert_result_pane_of(vcx, &second, &first);
        vcx.simulate_click(run, gpui_kit::Modifiers::default());
        render_workspace(vcx);
        assert_result_pane_of(vcx, &second, &first);
        vcx.simulate_keystrokes(crate::shortcuts::RUN_QUERY);
        render_workspace(vcx);
        assert_result_pane_of(vcx, &first, &second);

        // Enter and Space activate a focused tab without a mouse press on its group. Toolbar
        // clicks in the other group leave the focus on the tab.
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island is painted");
        let left_tab = gpui_kit::point(center.left() + px(40.), center.top() + px(17.));
        for key in ["enter", "space"] {
            vcx.simulate_click(left_tab, gpui_kit::Modifiers::default());
            render_workspace(vcx);
            vcx.simulate_click(run, gpui_kit::Modifiers::default());
            render_workspace(vcx);
            assert_result_pane_of(vcx, &second, &first);
            // Unlike `simulate_keystrokes`, this also releases the key, which is what activates.
            vcx.update(|window, cx| window.press(key, cx));
            render_workspace(vcx);
            assert_result_pane_of(vcx, &first, &second);
        }

        // A press on the close button that is released beside it selects the tab.
        vcx.simulate_click(run, gpui_kit::Modifiers::default());
        render_workspace(vcx);
        assert_result_pane_of(vcx, &second, &first);
        let close = vcx
            .update(|window, _| window.find_all(("close-tab", 0usize)))
            .into_iter()
            .map(|button| button.bounds())
            .find(|bounds| bounds.center().x < center.center().x)
            .expect("the left tab has a close button");
        let inside = gpui_kit::point(close.left() + px(0.5), close.center().y);
        let beside = gpui_kit::point(close.left() - px(1.), close.center().y);
        let modifiers = gpui_kit::Modifiers::default();
        vcx.simulate_mouse_down(inside, gpui_kit::MouseButton::Left, modifiers);
        vcx.simulate_mouse_up(beside, gpui_kit::MouseButton::Left, modifiers);
        render_workspace(vcx);
        assert_result_pane_of(vcx, &first, &second);

        // Object info opens in the result pane as well.
        click_group(vcx, false);
        vcx.simulate_click(run, gpui_kit::Modifiers::default());
        render_workspace(vcx);
        assert_result_pane_of(vcx, &second, &first);
        vcx.simulate_keystrokes("alt-f1");
        render_workspace(vcx);
        assert_result_pane_of(vcx, &first, &second);
        click_group(vcx, true);

        // Focus outside the dock keeps the last console's results in place.
        vcx.update(|window, cx| {
            let handle = workspace.read(cx).focus_handle.clone();
            handle.focus(window, cx);
        });
        render_workspace(vcx);
        assert_result_pane_of(vcx, &second, &first);

        // Selecting a tab from code moves the result pane even without focus.
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_dock_panel(first_id, window, cx));
        });
        render_workspace(vcx);
        assert_result_pane_of(vcx, &first, &second);

        click_group(vcx, true);
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.close_tab(second_id, window, cx));
        });
        render_workspace(vcx);
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).1),
            Some(first_id),
            "closing the tracked console falls back to the remaining one"
        );
    }

    #[gpui_kit::test]
    fn a_dragged_tab_becomes_the_one_in_use(cx: &mut TestAppContext) {
        let profiles = ["local", "reports", "live"].map(test_profile);
        let ids = profiles.each_ref().map(|profile| profile.id);
        let (workspace, vcx) = build_workspace(cx, profiles.to_vec());
        let [first, second, third] = ids.map(|id| {
            open_new_console(&workspace, vcx, id, None);
            workspace.read_with(vcx, |this, _| {
                let entry = this.consoles.most_recent(id).expect("console is open");
                entry.value.panel_id
            })
        });
        render_workspace(vcx);
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island is painted");
        let tab_y = center.top() + px(17.);
        let left_tab = gpui_kit::point(center.left() + px(40.), tab_y);
        let right_tab = gpui_kit::point(center.center().x + px(40.), tab_y);
        let left_edge = gpui_kit::point(center.left() + px(20.), center.center().y);
        let left_middle =
            gpui_kit::point(center.left() + center.size.width / 4., center.center().y);
        let right_edge = gpui_kit::point(center.right() - px(20.), center.center().y);
        let drag = |vcx: &mut VisualTestContext, from, to| {
            vcx.update(|window, cx| window.drag(from, to, cx));
            render_workspace(vcx);
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx))
        };

        // An inactive tab is dragged out of its own group.
        assert_eq!(
            drag(vcx, left_tab, right_edge),
            (vec![second, third, first], Some(first))
        );
        // It is dropped beside another group, which is not a click on the panel shown there.
        assert_eq!(
            drag(vcx, right_tab, left_edge),
            (vec![first, second, third], Some(first))
        );
        // A drag that ends outside the tab groups is forgotten with the next press, so text
        // dragged in from there does not select the tab.
        let outside = gpui_kit::point(center.left() / 2., center.center().y);
        let right_middle =
            gpui_kit::point(center.right() - center.size.width / 4., center.center().y);
        drag(vcx, right_tab, outside);
        assert_eq!(
            drag(vcx, outside, right_middle),
            (vec![first, second, third], Some(first))
        );
        // The same goes for a press on a control that hides the workspace below it from the mouse.
        let toggle = vcx
            .update(|window, _| window.find("titlebar-toggle-sidebar").bounds())
            .center();
        drag(vcx, right_tab, outside);
        assert_eq!(
            drag(vcx, toggle, right_middle),
            (vec![first, second, third], Some(first))
        );
        // The zoom button of the other group does not accept the tab, so nothing is used.
        let zoom = vcx
            .update(|window, _| window.find_all("dock-zoom-toggle"))
            .into_iter()
            .map(|button| button.bounds().center())
            .find(|position| position.x < center.center().x)
            .expect("the left group has a zoom button");
        assert_eq!(
            drag(vcx, right_tab, zoom),
            (vec![first, second, third], Some(first))
        );
        // A tab joins the other group and is closed there, which leaves that group in use.
        assert_eq!(
            drag(vcx, right_tab, left_middle),
            (vec![first, second, third], Some(second))
        );
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.close_tab(second, window, cx));
        });
        render_workspace(vcx);
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx)),
            (vec![first, third], Some(first))
        );
    }

    #[gpui_kit::test]
    fn switching_and_closing_tabs_stays_in_the_group_in_use(cx: &mut TestAppContext) {
        let mut profiles = ["local", "spare", "extra", "reports", "live"].map(test_profile);
        profiles[4].environment = Environment::Prod;
        let ids = profiles.each_ref().map(|profile| profile.id);
        let (workspace, vcx) = build_workspace(cx, profiles.to_vec());
        let [local, spare, extra, reports, live] = ids.map(|id| {
            open_new_console(&workspace, vcx, id, None);
            workspace.read_with(vcx, |this, _| {
                let entry = this.consoles.most_recent(id).expect("console is open");
                entry.value.panel_id
            })
        });
        // The left group holds "local". The right group shows "live", the production console.
        split_beside(&workspace, vcx, live, Placement::Left, local);
        click_group(vcx, false);
        let copilot = workspace.read_with(vcx, |this, _| this.copilot());
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                let prompt = Some("Explain this".to_string());
                this.open_copilot_for_focus(AgentFocus::General, prompt, window, cx);
            });
        });
        wait_for_copilot_prompt(&copilot, vcx, "Explain this");
        settle_copilot_animation(vcx);
        render_workspace(vcx);

        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island is painted");
        let first_right_tab = gpui_kit::point(center.center().x + px(40.), center.top() + px(17.));
        let active = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).1)
        };
        // Closing background tabs there, with the middle button or the close button, is not a use.
        let modifiers = gpui_kit::Modifiers::default();
        vcx.simulate_mouse_down(first_right_tab, gpui_kit::MouseButton::Middle, modifiers);
        vcx.simulate_mouse_up(first_right_tab, gpui_kit::MouseButton::Middle, modifiers);
        render_workspace(vcx);
        let close = vcx
            .update(|window, _| window.find_all(("close-tab", 0usize)))
            .into_iter()
            .map(|button| button.bounds().center())
            .find(|position| position.x > center.center().x)
            .expect("the right group has a close button");
        vcx.simulate_click(close, modifiers);
        render_workspace(vcx);
        workspace.read_with(vcx, |this, cx| {
            let dock = this.dock_area.read(cx);
            assert!(dock.panel(spare).is_none() && dock.panel(extra).is_none());
        });
        assert_eq!(active(vcx), Some(local));

        vcx.simulate_click(first_right_tab, gpui_kit::Modifiers::default());
        render_workspace(vcx);
        assert_eq!(active(vcx), Some(reports));
        assert!(
            copilot.read_with(vcx, |panel, _| !panel.turns().is_empty()),
            "passing over the production tab must not reset the conversation"
        );

        click_group(vcx, true);
        assert_eq!(active(vcx), Some(reports));
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.close_tab(reports, window, cx));
        });
        render_workspace(vcx);
        assert_eq!(active(vcx), Some(live), "the group in use keeps its place");
    }

    /// Asserts that keyboard focus, the result pane and the last used console agree on one tab.
    #[track_caller]
    fn assert_console_in_use(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        expected: PanelId,
    ) {
        let (focused, shown, recent) = workspace.update_in(vcx, |this, window, cx| {
            let focused = this
                .consoles
                .iter()
                .find(|entry| entry.value.panel.read(cx).editor_focused(window, cx))
                .map(|entry| entry.value.panel_id);
            let recent = this.consoles.most_recent_any();
            (
                focused,
                this.center_tabs(None, cx).1,
                recent.map(|entry| entry.value.panel_id),
            )
        });
        assert_eq!(focused, Some(expected), "keyboard focus");
        assert_eq!(shown, Some(expected), "result pane");
        assert_eq!(recent, Some(expected), "last used console");
    }

    /// Opens `count` consoles of one connection in a single group, in tab order.
    fn open_console_tabs(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        id: Uuid,
        count: usize,
    ) -> Vec<PanelId> {
        for _ in 0..count {
            open_new_console(workspace, vcx, id, None);
        }
        render_workspace(vcx);
        workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).0)
    }

    #[gpui_kit::test]
    fn close_shortcut_moves_the_result_pane_with_the_focus(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        // Focus events only reach an active window.
        vcx.update(|window, _| window.activate_window());
        let tabs = open_console_tabs(&workspace, vcx, id, 3);
        split_beside(&workspace, vcx, tabs[0], Placement::Right, tabs[2]);
        workspace.update_in(vcx, |this, window, cx| this.select_tab(1, window, cx));
        render_workspace(vcx);
        assert_console_in_use(&workspace, vcx, tabs[1]);

        // A toolbar click uses the right group but leaves the keyboard in the left one.
        let run = vcx
            .debug_bounds("sql-run")
            .expect("the run button is painted")
            .center();
        vcx.simulate_click(run, gpui_kit::Modifiers::default());
        render_workspace(vcx);
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).1),
            Some(tabs[2])
        );

        vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
        render_workspace(vcx);
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).0),
            [tabs[0], tabs[2]]
        );
        assert_console_in_use(&workspace, vcx, tabs[0]);
    }

    #[gpui_kit::test]
    fn closing_the_last_tab_of_a_group_keeps_focus_and_result_pane_together(
        cx: &mut TestAppContext,
    ) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        // Focus events only reach an active window.
        vcx.update(|window, _| window.activate_window());
        let tabs = open_console_tabs(&workspace, vcx, id, 4);
        for (beside, moved) in [(0, 1), (1, 2), (2, 3)] {
            split_beside(&workspace, vcx, tabs[beside], Placement::Right, tabs[moved]);
        }
        workspace.update_in(vcx, |this, window, cx| this.select_tab(1, window, cx));
        render_workspace(vcx);
        assert_console_in_use(&workspace, vcx, tabs[1]);

        vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
        render_workspace(vcx);
        assert_console_in_use(&workspace, vcx, tabs[0]);
    }

    #[gpui_kit::test]
    fn reopening_a_tab_in_a_split_layout_shows_its_result_pane(cx: &mut TestAppContext) {
        let profiles = vec![test_profile("local"), test_profile("reports")];
        let ids = [profiles[0].id, profiles[1].id];
        let (workspace, vcx) = build_workspace(cx, profiles);
        // Focus events only reach an active window.
        vcx.update(|window, _| window.activate_window());
        let [(_, first_id), (_, second_id)] = open_split_consoles(&workspace, vcx, ids[0], ids[1]);
        open_new_console(&workspace, vcx, ids[0], None);
        render_workspace(vcx);
        let extra = workspace.read_with(vcx, |this, _| {
            this.consoles.most_recent(ids[0]).unwrap().value.panel_id
        });
        assert_console_in_use(&workspace, vcx, extra);

        vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
        render_workspace(vcx);
        assert_console_in_use(&workspace, vcx, first_id);

        // Reopen while the other group is in use.
        click_group(vcx, true);
        assert_console_in_use(&workspace, vcx, second_id);
        vcx.update(|window, cx| window.dispatch_action(Box::new(ReopenClosedTab), cx));
        render_workspace(vcx);
        let reopened = workspace.read_with(vcx, |this, _| {
            this.consoles.most_recent(ids[0]).unwrap().value.panel_id
        });
        assert!(![first_id, second_id, extra].contains(&reopened));
        assert_console_in_use(&workspace, vcx, reopened);
        workspace.read_with(vcx, |this, cx| {
            assert_eq!(this.active_copilot_context(cx).1, Some(ids[0]));
            let snapshot = this.snapshot_session(cx);
            assert_eq!((snapshot.tabs.len(), snapshot.active_tab), (3, Some(1)));
        });
    }

    #[gpui_kit::test]
    fn number_shortcuts_move_the_result_pane_between_split_groups(cx: &mut TestAppContext) {
        let profiles = vec![test_profile("local"), test_profile("reports")];
        let ids = [profiles[0].id, profiles[1].id];
        let (workspace, vcx) = build_workspace(cx, profiles);
        // Focus events only reach an active window.
        vcx.update(|window, _| window.activate_window());
        let [(first, first_id), (second, second_id)] =
            open_split_consoles(&workspace, vcx, ids[0], ids[1]);

        for (shortcut, left) in [(0, true), (1, false), (0, true), (8, false)] {
            vcx.update(|window, cx| window.press(crate::shortcuts::SELECT_TAB[shortcut], cx));
            render_workspace(vcx);
            if left {
                assert_console_in_use(&workspace, vcx, first_id);
                assert_result_pane_of(vcx, &first, &second);
            } else {
                assert_console_in_use(&workspace, vcx, second_id);
                assert_result_pane_of(vcx, &second, &first);
            }
        }
    }

    #[gpui_kit::test]
    fn sql_result_orientation_toggles_between_bottom_and_right_and_persists(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let store = Arc::new(SessionStore::new(path));
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![profile],
            Some(store.clone()),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        render_workspace(vcx);

        assert_eq!(
            workspace.read_with(vcx, |this, _| this.sql_result_orientation),
            ResultSplitOrientation::Bottom
        );
        let center = vcx
            .debug_bounds("center-island")
            .expect("the SQL editor island is painted");
        let result = vcx
            .debug_bounds("sql-result-island")
            .expect("the SQL result island is painted");
        let vertical_gap = (result.top() - center.bottom()).as_f32();
        assert!(
            (vertical_gap - 6.0).abs() <= 1.0,
            "bottom-docked results keep the 6px vertical gutter, got {vertical_gap}px"
        );

        vcx.update(|window, cx| {
            window.click("sql-toggle-result-orientation", cx);
        });
        render_workspace(vcx);
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.sql_result_orientation),
            ResultSplitOrientation::Right
        );
        let center = vcx
            .debug_bounds("center-island")
            .expect("the SQL editor island stays painted");
        let result = vcx
            .debug_bounds("sql-result-island")
            .expect("the SQL result island stays painted");
        let horizontal_gap = (result.left() - center.right()).as_f32();
        assert!(
            (horizontal_gap - 6.0).abs() <= 1.0,
            "right-docked results use a 6px horizontal gutter, got {horizontal_gap}px \
             (center {center:?}, result {result:?})"
        );
        assert!(
            (center.top() - result.top()).abs() <= px(1.)
                && (center.bottom() - result.bottom()).abs() <= px(1.),
            "center and result islands align vertically when docked right: \
             center {center:?}, result {result:?}"
        );
        assert!(
            result.size.width >= px(400.) && result.size.width <= px(440.),
            "the default right-docked result width should be ~420px, got {:?}",
            result.size.width
        );

        let snapshot = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        assert_eq!(
            snapshot.sql_result_orientation,
            ResultSplitOrientation::Right
        );
        let json = serde_json::to_string(&snapshot).expect("encode session");
        let decoded: WorkspaceSession = serde_json::from_str(&json).expect("decode session");
        assert_eq!(
            decoded.sql_result_orientation,
            ResultSplitOrientation::Right
        );
        workspace.read_with(vcx, |this, cx| this.flush_session(cx));
        match store.load() {
            LoadOutcome::Loaded(saved) => {
                assert_eq!(saved.sql_result_orientation, ResultSplitOrientation::Right)
            }
            other => panic!("expected a saved session, got {other:?}"),
        }

        vcx.update(|window, cx| {
            window.click("sql-toggle-result-orientation", cx);
        });
        render_workspace(vcx);
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.sql_result_orientation),
            ResultSplitOrientation::Bottom
        );
        let center = vcx
            .debug_bounds("center-island")
            .expect("the SQL editor island is painted");
        let result = vcx
            .debug_bounds("sql-result-island")
            .expect("the SQL result island is painted");
        let vertical_gap = (result.top() - center.bottom()).as_f32();
        assert!(
            (vertical_gap - 6.0).abs() <= 1.0,
            "toggling back restores bottom-docked results, got {vertical_gap}px"
        );
    }

    #[gpui_kit::test]
    fn two_new_console_events_open_two_leased_consoles(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        open_new_console(&workspace, vcx, id, None);
        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });

        let keys: Vec<_> = workspace.read_with(vcx, |this, _| {
            let mut entries: Vec<_> = this.consoles.iter().collect();
            entries.sort_by_key(|entry| entry.ordinal);
            entries.into_iter().map(|entry| entry.key).collect()
        });
        assert_eq!(keys.len(), 2, "two events open two console tabs");
        assert_ne!(keys[0], keys[1], "each console is a distinct panel entity");
        assert_eq!(
            console_titles(&workspace, vcx),
            vec!["console_1 [local]", "console_2 [local]"]
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.connections.read(cx).lease_count(id)),
            2,
            "each open console holds one lease"
        );

        let close_panel_id = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(id)
                    .map(|entry| entry.value.panel_id)
            })
            .expect("a recent console is open");
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.close_tab(close_panel_id, window, cx));
        });
        vcx.run_until_parked();

        assert_eq!(
            console_titles(&workspace, vcx),
            vec!["console_1 [local]"],
            "closing one console leaves the other tab open"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.connections.read(cx).lease_count(id)),
            1,
            "closing one console releases exactly one lease"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| { this.connections.read(cx).status(id) }),
            ConnectionStatus::Ready,
            "closing a console never disconnects the shared connection"
        );
    }

    #[gpui_kit::test]
    fn double_clicking_tables_opens_dedicated_console_tabs_and_reuses_them(
        cx: &mut TestAppContext,
    ) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        let manual = workspace.read_with(vcx, |this, cx| {
            this.consoles
                .iter_connection(id)
                .find(|entry| entry.value.panel.read(cx).table_source().is_none())
                .map(|entry| (entry.key, entry.value.panel.clone(), entry.value.panel_id))
                .expect("the manual console exists")
        });
        assert_eq!(
            manual.1.read_with(vcx, |panel, _| panel.console_title()),
            "console_1 [local]"
        );
        let console_text = |panel: &Entity<SqlPanel>, vcx: &mut VisualTestContext| -> String {
            panel.read_with(vcx, |panel, cx| match panel.saved_tab(cx) {
                SavedTab::Sql { text, .. } => text,
                other => panic!("expected a SQL tab, got {other:?}"),
            })
        };
        assert!(console_text(&manual.1, vcx).is_empty());

        let table = |name: &str| TableRef {
            schema: Some("public".to_string()),
            name: name.to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        };
        let users = table("users");
        let orders = table("orders");

        // Double-clicking `users` opens a brand-new tab titled with the table name and leaves
        // the existing manual console completely untouched.
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("analytics".to_string()),
                table: users.clone(),
            },
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.consoles.iter().count()),
            2,
            "the table opens its own tab next to console_1"
        );
        let titles = console_titles(&workspace, vcx);
        assert!(
            titles.contains(&"console_1 [local]".to_string()),
            "{titles:?}"
        );
        assert!(titles.contains(&"users".to_string()), "{titles:?}");
        let users_entry = workspace.read_with(vcx, |this, cx| {
            this.consoles
                .iter_connection(id)
                .find(|entry| {
                    entry
                        .value
                        .panel
                        .read(cx)
                        .table_source()
                        .is_some_and(|source| source.name == "users")
                })
                .map(|entry| (entry.key, entry.value.panel.clone(), entry.value.panel_id))
                .expect("the users tab exists")
        });
        assert_eq!(
            users_entry
                .1
                .read_with(vcx, |panel, _| panel.console_title()),
            "users"
        );
        let users_text = console_text(&users_entry.1, vcx);
        assert!(users_text.starts_with("SELECT * FROM"), "{users_text:?}");
        assert!(
            users_text.contains("\"public\".\"users\""),
            "{users_text:?}"
        );
        assert!(
            console_text(&manual.1, vcx).is_empty(),
            "the existing console_1 query must stay untouched"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| {
                this.consoles.most_recent(id).map(|entry| entry.key)
            }),
            Some(users_entry.0)
        );
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("sql-result-pane").is_some(),
            "the table tab binds its external result pane"
        );

        // A second table gets its own tab and leaves the users tab and its query intact.
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("analytics".to_string()),
                table: orders.clone(),
            },
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.consoles.iter().count()),
            3
        );
        let titles = console_titles(&workspace, vcx);
        assert!(
            titles.contains(&"console_1 [local]".to_string())
                && titles.contains(&"users".to_string())
                && titles.contains(&"orders".to_string()),
            "{titles:?}"
        );
        let orders_entry = workspace.read_with(vcx, |this, cx| {
            this.consoles
                .iter_connection(id)
                .find(|entry| {
                    entry
                        .value
                        .panel
                        .read(cx)
                        .table_source()
                        .is_some_and(|source| source.name == "orders")
                })
                .map(|entry| (entry.key, entry.value.panel.clone()))
                .expect("the orders tab exists")
        });
        let orders_text = console_text(&orders_entry.1, vcx);
        assert!(orders_text.starts_with("SELECT * FROM"), "{orders_text:?}");
        assert!(
            orders_text.contains("\"public\".\"orders\""),
            "{orders_text:?}"
        );
        assert_eq!(
            console_text(&users_entry.1, vcx),
            users_text,
            "the users tab keeps its query"
        );
        assert!(console_text(&manual.1, vcx).is_empty());

        // Double-clicking `users` again focuses its existing tab instead of duplicating it.
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("analytics".to_string()),
                table: users.clone(),
            },
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.consoles.iter().count()),
            3,
            "reopening a table must not create a duplicate tab"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| {
                this.consoles.most_recent(id).map(|entry| entry.key)
            }),
            Some(users_entry.0),
            "the existing users tab becomes the most recent one"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).1),
            Some(users_entry.2),
            "the existing users tab is selected in the dock"
        );
        assert_eq!(console_text(&users_entry.1, vcx), users_text);
        assert_eq!(console_text(&orders_entry.1, vcx), orders_text);
    }

    #[gpui_kit::test]
    fn table_tabs_do_not_steal_manual_console_ordinals(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("analytics".to_string()),
                table: TableRef {
                    schema: Some("public".to_string()),
                    name: "users".to_string(),
                    kind: "table".to_string(),
                    row_estimate: None,
                },
            },
        );
        open_new_console(&workspace, vcx, id, None);
        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });

        let titles = console_titles(&workspace, vcx);
        assert!(titles.contains(&"users".to_string()), "{titles:?}");
        assert!(
            titles.contains(&"console_1 [local]".to_string()),
            "manual consoles still start at console_1: {titles:?}"
        );
        assert!(
            titles.contains(&"console_2 [local]".to_string()),
            "table tabs must not consume manual console numbers: {titles:?}"
        );
    }

    #[gpui_kit::test]
    fn table_console_tab_round_trips_through_the_saved_session(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let profile = test_profile("local");
        let id = profile.id;
        let users = TableRef {
            schema: Some("public".to_string()),
            name: "users".to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        };

        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![profile.clone()],
            Some(Arc::new(SessionStore::new(path.clone()))),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("analytics".to_string()),
                table: users.clone(),
            },
        );
        let session = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        let SavedTab::Sql {
            table_source: Some(source),
            text,
            ..
        } = session.tabs.first().expect("the table tab is saved")
        else {
            panic!("expected a table SQL tab, got {:?}", session.tabs);
        };
        assert_eq!(source.name, "users");
        assert_eq!(source.connection_id, id);
        assert_eq!(source.database.as_deref(), Some("analytics"));
        assert_eq!(source.schema.as_deref(), Some("public"));
        assert!(text.starts_with("SELECT * FROM"), "{text:?}");
        let encoded = serde_json::to_string(&session).expect("encode session");
        let decoded: WorkspaceSession = serde_json::from_str(&encoded).expect("decode session");
        assert_eq!(decoded.tabs, session.tabs);

        let restore_path = dir.path().join("restored_state.json");
        SessionStore::new(restore_path.clone())
            .save(1, &session)
            .expect("seed restored session");
        let (restored, vcx) = build_workspace_with(
            cx,
            vec![profile],
            Some(Arc::new(SessionStore::new(restore_path))),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            restored.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        assert_eq!(console_titles(&restored, vcx), vec!["users"]);
        let restored_entry = restored.read_with(vcx, |this, cx| {
            this.consoles
                .iter_connection(id)
                .next()
                .map(|entry| {
                    (
                        entry.key,
                        entry.value.panel_id,
                        entry.value.panel.read(cx).console_title(),
                        entry.value.panel.read(cx).table_source().cloned(),
                    )
                })
                .expect("the restored table tab exists")
        });
        assert_eq!(restored_entry.2, "users");
        assert_eq!(restored_entry.3, Some(source.clone()));

        // Reopening the restored table focuses that tab instead of opening another one.
        emit_explorer_event(
            &restored,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("analytics".to_string()),
                table: users,
            },
        );
        assert_eq!(
            restored.read_with(vcx, |this, _| this.consoles.iter().count()),
            1
        );
        assert_eq!(
            restored.read_with(vcx, |this, _| {
                this.consoles.most_recent(id).map(|entry| entry.key)
            }),
            Some(restored_entry.0)
        );
        assert_eq!(
            restored.read_with(vcx, |this, cx| this.center_tabs(None, cx).1),
            Some(restored_entry.1)
        );
    }

    #[gpui_kit::test]
    fn renaming_updates_both_console_titles_and_deleting_closes_both(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        open_new_console(&workspace, vcx, id, None);
        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        assert_eq!(
            console_titles(&workspace, vcx),
            vec!["console_1 [local]", "console_2 [local]"]
        );

        let renamed = workspace.read_with(vcx, |this, cx| {
            let mut profile = this
                .profiles
                .read(cx)
                .profile(id)
                .expect("profile loaded")
                .clone();
            profile.name = "renamed".to_string();
            profile
        });
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles.update(cx, |model, cx| {
                    model.save(renamed, None, cx).detach();
                });
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles
                    .read(cx)
                    .profile(id)
                    .is_some_and(|profile| profile.name == "renamed")
                    && this
                        .consoles
                        .iter()
                        .all(|entry| entry.value.panel.read(cx).profile().name == "renamed")
            })
        });
        assert_eq!(
            console_titles(&workspace, vcx),
            vec!["console_1 [renamed]", "console_2 [renamed]"],
            "renaming the profile updates every open console title"
        );

        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles.update(cx, |model, cx| {
                    model.delete(id, cx).detach();
                });
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles.read(cx).profiles.is_empty()
                    && this.consoles.is_empty()
                    && this.dock_area.read(cx).is_empty(DockPlacement::Center, cx)
            })
        });
        assert_eq!(
            workspace.read_with(vcx, |this, cx| {
                (
                    this.connections.read(cx).status(id),
                    this.connections.read(cx).lease_count(id),
                )
            }),
            (ConnectionStatus::Idle, 0),
            "deleting the profile closes both consoles and drops their leases/session"
        );
    }

    #[gpui_kit::test]
    fn restored_workspace_round_trips_tabs_without_connecting_inactive_ones(
        cx: &mut TestAppContext,
    ) {
        let counters = Arc::new(SqlCounters::default());
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let postgres = test_profile("local");
        let minio = test_minio_profile("objects");
        let session = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                SavedTab::Sql {
                    connection_id: postgres.id,
                    ordinal: 2,
                    database: Some("analytics".to_string()),
                    text: "SELECT 2".to_string(),
                    table_source: None,
                },
                SavedTab::Sql {
                    connection_id: postgres.id,
                    ordinal: 3,
                    database: Some("warehouse".to_string()),
                    text: "SELECT 3".to_string(),
                    table_source: None,
                },
                SavedTab::Bucket {
                    connection_id: minio.id,
                    bucket: "photos".to_string(),
                    prefix: "2024/".to_string(),
                },
                SavedTab::Sql {
                    connection_id: postgres.id,
                    ordinal: 1,
                    database: Some("postgres".to_string()),
                    text: "SELECT 1".to_string(),
                    table_source: None,
                },
            ],
            active_tab: Some(0),
            sidebar: SavedSidebar {
                collapsed: false,
                width: Some(360.0),
            },
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };
        let seed_store = SessionStore::new(path.clone());
        seed_store.save(1, &session).expect("seed session");

        let workspace_store = Arc::new(SessionStore::new(path));
        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![postgres.clone(), minio.clone()],
            Some(workspace_store),
            counters.clone(),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections
                    .read(cx)
                    .database_status(postgres.id, "analytics")
                    == ConnectionStatus::Ready
            })
        });
        for _ in 0..10 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        let restored = workspace.read_with(vcx, |this, cx| {
            (
                this.snapshot_session(cx),
                this.consoles
                    .most_recent(postgres.id)
                    .map(|entry| entry.ordinal),
                this.profiles.read(cx).selected,
            )
        });
        let mut expected_session = session.clone();
        expected_session.window = restored.0.window;
        assert_eq!(
            restored.0, expected_session,
            "restored tabs keep their exact order, SQL text, databases, ordinals, active tab and sidebar"
        );
        assert_eq!(
            restored.1,
            Some(2),
            "the active restored console becomes the most recently used one"
        );
        assert_eq!(
            restored.2, None,
            "restoring tabs must not change the explorer selection"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| {
                let manager = this.connections.read(cx);
                (
                    manager.status(postgres.id),
                    manager.database_status(postgres.id, "analytics"),
                    manager.database_status(postgres.id, "warehouse"),
                    manager.status(minio.id),
                    manager.lease_count(postgres.id),
                    manager.lease_count(minio.id),
                )
            }),
            (
                ConnectionStatus::Idle,
                ConnectionStatus::Ready,
                ConnectionStatus::Idle,
                ConnectionStatus::Idle,
                3,
                1,
            ),
            "only the active restored SQL console connects; inactive consoles and domain tabs stay idle"
        );
        assert_eq!(
            counters.connects(),
            1,
            "exactly one provider connection is opened for the active tab"
        );
        assert_eq!(
            counters.executes(),
            0,
            "restoring consoles must never execute SQL"
        );
    }

    #[gpui_kit::test]
    fn editing_profile_does_not_connect_dormant_restored_consoles(cx: &mut TestAppContext) {
        let counters = Arc::new(SqlCounters::default());
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let postgres = test_profile("local");
        let id = postgres.id;
        let session = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![
                SavedTab::Sql {
                    connection_id: id,
                    ordinal: 1,
                    database: Some("postgres".to_string()),
                    text: "SELECT 1".to_string(),
                    table_source: None,
                },
                SavedTab::Sql {
                    connection_id: id,
                    ordinal: 2,
                    database: Some("analytics".to_string()),
                    text: "SELECT 2".to_string(),
                    table_source: None,
                },
            ],
            active_tab: Some(0),
            sidebar: SavedSidebar::default(),
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };
        SessionStore::new(path.clone())
            .save(1, &session)
            .expect("seed session");
        let workspace_store = Arc::new(SessionStore::new(path));
        let (workspace, vcx) =
            build_workspace_with(cx, vec![postgres], Some(workspace_store), counters.clone());
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        assert_eq!(
            workspace.read_with(vcx, |this, cx| {
                (
                    this.connections.read(cx).database_status(id, "analytics"),
                    this.connections.read(cx).lease_count(id),
                )
            }),
            (ConnectionStatus::Idle, 2),
            "only the active restored console connects; the dormant one stays idle"
        );
        assert_eq!(counters.connects(), 1);

        let edited = workspace.read_with(vcx, |this, cx| {
            let mut profile = this
                .profiles
                .read(cx)
                .profile(id)
                .expect("profile loaded")
                .clone();
            profile.host = "db.internal".to_string();
            profile
        });
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles
                    .update(cx, |model, cx| model.save(edited, None, cx).detach());
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles
                    .read(cx)
                    .profile(id)
                    .is_some_and(|profile| profile.host == "db.internal")
            })
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
                    && counters.connects() >= 2
            })
        });
        for _ in 0..20 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).database_status(id, "analytics")
            }),
            ConnectionStatus::Idle,
            "editing the profile must not open a dormant restored console's database"
        );
        assert_eq!(
            counters.connects(),
            2,
            "only the active session reconnects with the edited profile"
        );
        let hosts: Vec<String> = workspace.read_with(vcx, |this, cx| {
            this.consoles
                .iter()
                .map(|entry| entry.value.panel.read(cx).profile().host.clone())
                .collect()
        });
        assert_eq!(
            hosts,
            vec!["db.internal".to_string(), "db.internal".to_string()],
            "both active and dormant consoles pick up the edited profile snapshot"
        );
    }

    #[gpui_kit::test]
    fn startup_guard_writes_nothing_and_keeps_existing_session_on_profile_error(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let existing = WorkspaceSession {
            version: SESSION_VERSION,
            tabs: vec![SavedTab::Summary {
                connection_id: Uuid::new_v4(),
            }],
            active_tab: Some(0),
            sidebar: SavedSidebar {
                collapsed: false,
                width: Some(300.0),
            },
            copilot: SavedCopilot::default(),
            sql_result_orientation: ResultSplitOrientation::Bottom,
            window: None,
        };
        let bytes = serde_json::to_vec_pretty(&existing).expect("encode session");
        fs::write(&path, &bytes).expect("seed session");

        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let _release_on_drop = ReleaseGateOnDrop(gate.clone());
        let profile_store: Arc<dyn ProfileStore> =
            Arc::new(GatedProfileStore { gate: gate.clone() });
        let session_store = Arc::new(SessionStore::new(path.clone()));
        install_test_services(
            cx,
            profile_store,
            Some(session_store),
            Arc::new(SqlCounters::default()),
        );
        let (workspace, vcx) = add_workspace_window(cx);

        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.loaded_session.is_some())
        });
        assert!(
            matches!(
                workspace.read_with(vcx, |this, _| this.loaded_session.clone()),
                Some(LoadOutcome::Loaded(_))
            ),
            "the existing session document is loaded before the profile list finishes"
        );
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.toggle_sidebar(cx);
                this.mark_session_dirty(cx);
                this.flush_session(cx);
            });
        });
        std::thread::sleep(Duration::from_millis(820));
        vcx.run_until_parked();

        let before_release = fs::read(&path).expect("session file still exists");
        let phase_while_waiting = workspace.read_with(vcx, |this, _| this.session_phase);
        assert_eq!(
            phase_while_waiting,
            SessionPhase::Waiting,
            "nothing may save while the profile load has not completed"
        );
        assert_eq!(
            before_release, bytes,
            "the existing session document must not be overwritten before restore"
        );

        release_gate(&gate);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| this.profiles.read(cx).load_error.is_some())
        });
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.session_phase),
            SessionPhase::Waiting,
            "a profile load error keeps session restore waiting"
        );
        assert!(
            !workspace.read_with(vcx, |this, cx| this.profiles.read(cx).loaded),
            "a failed profile load never marks the profile model loaded"
        );
        assert_eq!(
            fs::read(&path).expect("session file still exists"),
            bytes,
            "a failed profile load must leave the saved session untouched"
        );
    }

    #[gpui_kit::test]
    fn closing_the_window_flushes_the_pending_session_save(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let profile = test_profile("local");
        let id = profile.id;
        let session_store = Arc::new(SessionStore::new(path.clone()));
        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![profile],
            Some(session_store),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });

        open_new_console(&workspace, vcx, id, None);
        let panel = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(id)
                    .map(|entry| entry.value.panel.clone())
            })
            .expect("the console opens");
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.focus_editor(window, cx));
        });
        vcx.run_until_parked();
        vcx.simulate_input("SELECT 42");
        vcx.run_until_parked();
        assert!(
            !path.exists(),
            "the 750 ms debounce has not written the session yet"
        );

        vcx.update(|window, _cx| window.remove_window());
        drop(workspace);
        vcx.cx.update(|_| {});

        let saved = fs::read_to_string(&path).expect("closing the window flushes the session");
        let session: WorkspaceSession = serde_json::from_str(&saved).expect("valid session json");
        assert_eq!(
            session.tabs,
            vec![SavedTab::Sql {
                connection_id: id,
                ordinal: 1,
                database: Some("postgres".to_string()),
                text: "SELECT 42".to_string(),
                table_source: None,
            }],
            "the typed SQL is flushed before the debounce expires"
        );
        assert_eq!(session.active_tab, Some(0));
    }

    #[gpui_kit::test]
    fn without_a_session_global_no_session_file_is_created(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) =
            build_workspace_with(cx, vec![profile], None, Arc::new(SqlCounters::default()));
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.session_phase),
            SessionPhase::Disabled
        );
        assert!(workspace.read_with(vcx, |this, _| this.session_store.is_none()));

        open_new_console(&workspace, vcx, id, None);
        vcx.run_until_parked();
        workspace.update(vcx, |this, cx| {
            this.toggle_sidebar(cx);
            this.mark_session_dirty(cx);
            this.flush_session(cx);
        });
        std::thread::sleep(Duration::from_millis(50));
        vcx.run_until_parked();

        vcx.update(|window, _cx| window.remove_window());
        drop(workspace);
        vcx.cx.update(|_| {});

        assert!(
            !path.exists(),
            "without a SharedSessionStore global the workspace must never touch disk"
        );
        assert!(
            fs::read_dir(dir.path())
                .expect("read temp dir")
                .next()
                .is_none(),
            "no session or temporary file may be created"
        );
    }

    fn diagram_panel_entity(
        workspace: &Entity<WorkspaceView>,
        vcx: &VisualTestContext,
    ) -> Option<Entity<DiagramPanel>> {
        workspace.read_with(vcx, |this, _| {
            this.diagram_panels
                .values()
                .find_map(|tab| match &tab.panel {
                    OpenPanel::Diagram(panel) => Some(panel.clone()),
                    _ => None,
                })
        })
    }

    #[gpui_kit::test]
    fn show_diagram_opens_focuses_closes_and_never_persists_a_tab(cx: &mut TestAppContext) {
        let counters = Arc::new(SqlCounters::default());
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());

        let event = ExplorerEvent::ShowDiagram {
            connection_id: id,
            database: Some("postgres".to_string()),
            scope: DiagramScope::Database,
        };
        emit_explorer_event(&workspace, vcx, event.clone());
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
                    && this.diagram_panels.values().any(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Diagram(panel)
                                if matches!(panel.read(cx).load_state(), DiagramLoadState::Ready(_))
                        )
                    })
            })
        });
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        vcx.run_until_parked();

        let panel = diagram_panel_entity(&workspace, vcx).expect("diagram tab opens");
        let panel_id = workspace.read_with(vcx, |this, _| {
            assert_eq!(this.diagram_panels.len(), 1);
            this.diagram_panels
                .values()
                .next()
                .map(|tab| tab.panel_id())
                .expect("diagram tab registered")
        });
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.scope(), &DiagramScope::Database);
            assert_eq!(panel.database(), Some("postgres"));
            assert_eq!(panel.diagram_title(), "diagram [postgres]");
            let schema = panel.schema().expect("diagram loaded");
            assert_eq!(schema.tables.len(), 2);
            assert_eq!(schema.relations.len(), 1);
            assert_eq!(panel.positions().len(), 2);
        });
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.connections.read(cx).lease_count(id)),
            1,
            "the diagram panel holds one connection lease"
        );
        assert_eq!(counters.diagram_loads(), 1);
        assert!(vcx.debug_bounds("diagram-panel").is_some());
        assert!(vcx.debug_bounds("diagram-card-0").is_some());

        // Reopening the same diagram focuses the existing tab instead of opening a second one.
        emit_explorer_event(&workspace, vcx, event);
        vcx.run_until_parked();
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.diagram_panels.len()),
            1,
            "reopening the same diagram must not add another tab"
        );
        let reopened = diagram_panel_entity(&workspace, vcx).expect("diagram tab still open");
        assert_eq!(reopened.entity_id(), panel.entity_id());
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.connections.read(cx).lease_count(id)),
            1
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).1),
            Some(panel_id),
            "the existing diagram tab is selected"
        );
        assert_eq!(
            counters.diagram_loads(),
            1,
            "focusing the existing tab must not reload the diagram"
        );

        // Diagram tabs are session-only: snapshot_session ignores them.
        let snapshot = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        assert!(
            snapshot.tabs.is_empty(),
            "ER diagram tabs are not persisted in WorkspaceSession"
        );

        // Closing the tab forgets it, empties the center dock and releases the lease.
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.close_tab(panel_id, window, cx));
        });
        vcx.run_until_parked();
        assert!(
            workspace.read_with(vcx, |this, _| this.diagram_panels.is_empty()),
            "closing the tab drops the diagram registry entry"
        );
        assert!(
            workspace.read_with(vcx, |this, cx| {
                this.dock_area.read(cx).is_empty(DockPlacement::Center, cx)
            }),
            "closing the only diagram tab leaves the center dock empty"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.connections.read(cx).lease_count(id)),
            0,
            "closing the diagram tab releases its lease"
        );
    }

    #[gpui_kit::test]
    fn show_diagram_on_secondary_database_connects_that_database(cx: &mut TestAppContext) {
        let counters = Arc::new(SqlCounters::default());
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowDiagram {
                connection_id: id,
                database: Some("analytics".to_string()),
                scope: DiagramScope::Database,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).database_status(id, "analytics")
                    == ConnectionStatus::Ready
                    && this.diagram_panels.values().any(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Diagram(panel)
                                if matches!(panel.read(cx).load_state(), DiagramLoadState::Ready(_))
                        )
                    })
            })
        });

        let panel = diagram_panel_entity(&workspace, vcx).expect("diagram tab opens");
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.database(), Some("analytics"));
            assert_eq!(panel.diagram_title(), "diagram [analytics]");
        });
    }

    #[gpui_kit::test]
    fn selected_table_diagram_order_focuses_the_same_tab(cx: &mut TestAppContext) {
        let counters = Arc::new(SqlCounters::default());
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());
        let alpha = TableId {
            schema: "public".to_string(),
            name: "alpha".to_string(),
        };
        let beta = TableId {
            schema: "public".to_string(),
            name: "beta".to_string(),
        };
        let gamma = TableId {
            schema: "public".to_string(),
            name: "gamma".to_string(),
        };

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowDiagram {
                connection_id: id,
                database: Some("postgres".to_string()),
                scope: DiagramScope::tables(vec![beta.clone(), alpha.clone()]),
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
                    && this.diagram_panels.values().any(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Diagram(panel)
                                if matches!(panel.read(cx).load_state(), DiagramLoadState::Ready(_))
                        )
                    })
            })
        });
        let panel = diagram_panel_entity(&workspace, vcx).expect("scoped diagram tab opens");
        let panel_id = workspace.read_with(vcx, |this, _| {
            assert_eq!(this.diagram_panels.len(), 1);
            this.diagram_panels
                .values()
                .next()
                .map(|tab| tab.panel_id())
                .expect("diagram tab registered")
        });
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.diagram_title(), "diagram [public.alpha, public.beta]");
        });
        assert_eq!(counters.diagram_loads(), 1);

        // The reverse selection order resolves to the same canonical tab key.
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowDiagram {
                connection_id: id,
                database: Some("postgres".to_string()),
                scope: DiagramScope::Tables(vec![beta.clone(), alpha.clone()]),
            },
        );
        vcx.run_until_parked();
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.diagram_panels.len()),
            1,
            "selecting (A, B) and (B, A) must focus one diagram tab"
        );
        let focused = diagram_panel_entity(&workspace, vcx).expect("diagram tab still open");
        assert_eq!(focused.entity_id(), panel.entity_id());
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).1),
            Some(panel_id)
        );
        assert_eq!(
            counters.diagram_loads(),
            1,
            "focusing the existing selected-tables diagram must not reload it"
        );

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowDiagram {
                connection_id: id,
                database: Some("postgres".to_string()),
                scope: DiagramScope::Tables(vec![gamma, beta, alpha]),
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.diagram_panels.len() == 2)
        });
        let titles: Vec<String> = workspace.read_with(vcx, |this, cx| {
            this.diagram_panels
                .values()
                .filter_map(|tab| match &tab.panel {
                    OpenPanel::Diagram(panel) => Some(panel.read(cx).diagram_title()),
                    _ => None,
                })
                .collect()
        });
        assert!(
            titles
                .iter()
                .any(|title| title == "diagram [public.alpha +2]"),
            "expected the abbreviated 3+ table title, got {titles:?}"
        );
    }

    #[gpui_kit::test]
    fn editing_connection_endpoint_refreshes_open_diagram_panels(cx: &mut TestAppContext) {
        let counters = Arc::new(SqlCounters::default());
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowDiagram {
                connection_id: id,
                database: Some("postgres".to_string()),
                scope: DiagramScope::Database,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
                    && this.diagram_panels.values().any(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Diagram(panel)
                                if matches!(panel.read(cx).load_state(), DiagramLoadState::Ready(_))
                        )
                    })
            })
        });
        assert_eq!(counters.diagram_loads(), 1);

        let updated = workspace.read_with(vcx, |this, cx| {
            let mut profile = this
                .profiles
                .read(cx)
                .profile(id)
                .expect("profile loaded")
                .clone();
            profile.host = "127.0.0.2".to_string();
            profile
        });
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles
                    .update(cx, |model, cx| model.save(updated, None, cx).detach());
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles
                    .read(cx)
                    .profile(id)
                    .is_some_and(|profile| profile.host == "127.0.0.2")
                    && this.diagram_panels.values().all(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Diagram(panel)
                                if panel.read(cx).profile().host == "127.0.0.2"
                                    && matches!(
                                        panel.read(cx).load_state(),
                                        DiagramLoadState::Ready(_)
                                    )
                        )
                    })
            })
        });
        assert_eq!(
            counters.diagram_loads(),
            2,
            "editing the connection endpoint must reload open diagrams"
        );
        let panel = diagram_panel_entity(&workspace, vcx).expect("diagram tab open");
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.profile().host, "127.0.0.2");
            assert!(matches!(panel.load_state(), DiagramLoadState::Ready(_)));
        });
    }

    #[gpui_kit::test]
    fn editing_only_the_connection_color_updates_open_diagram_panels(cx: &mut TestAppContext) {
        let counters = Arc::new(SqlCounters::default());
        let profile = test_profile("local");
        let id = profile.id;
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());

        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowDiagram {
                connection_id: id,
                database: Some("postgres".to_string()),
                scope: DiagramScope::Database,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
                    && this.diagram_panels.values().any(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Diagram(panel)
                                if matches!(panel.read(cx).load_state(), DiagramLoadState::Ready(_))
                        )
                    })
            })
        });
        assert_eq!(counters.connects(), 1);
        assert_eq!(counters.diagram_loads(), 1);

        let mut colored = workspace.read_with(vcx, |this, cx| {
            let mut profile = this
                .profiles
                .read(cx)
                .profile(id)
                .expect("profile loaded")
                .clone();
            profile.color = Some(ConnectionColor::Emerald);
            profile
        });
        colored.id = id;
        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles
                    .update(cx, |model, cx| model.save(colored, None, cx).detach());
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles
                    .read(cx)
                    .profile(id)
                    .is_some_and(|profile| profile.color == Some(ConnectionColor::Emerald))
                    && this.diagram_panels.values().all(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Diagram(panel)
                                if panel.read(cx).profile().color == Some(ConnectionColor::Emerald)
                        )
                    })
            })
        });
        assert_eq!(
            counters.connects(),
            1,
            "editing only the color must not reconnect the session"
        );
        assert_eq!(
            counters.diagram_loads(),
            1,
            "a color edit must not reload the diagram"
        );
        let panel = diagram_panel_entity(&workspace, vcx).expect("diagram tab open");
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.profile().color, Some(ConnectionColor::Emerald));
            assert!(matches!(panel.load_state(), DiagramLoadState::Ready(_)));
        });
    }

    #[gpui_kit::test]
    fn explorer_and_center_islands_have_a_gutter_and_collapse_without_a_rail(
        cx: &mut TestAppContext,
    ) {
        let profile = test_profile("local");
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        render_workspace(vcx);

        let explorer = vcx
            .debug_bounds("explorer-island")
            .expect("the explorer island is painted");
        let explorer_left = explorer.left();
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island is painted");
        let gap = (center.left() - explorer.right()).as_f32();
        assert!(
            (gap - 6.0).abs() <= 1.0,
            "the explorer-to-center gutter must be ~6px, got {gap}px (explorer {explorer:?}, center {center:?})"
        );

        vcx.update(|window, cx| {
            window.click("titlebar-toggle-sidebar", cx);
        });
        render_workspace(vcx);
        assert!(
            workspace.read_with(vcx, |this, _| {
                this.sidebar_collapsed && this.sidebar_animating_collapse
            }),
            "the sidebar enters the collapsing animation state"
        );
        assert!(
            vcx.debug_bounds("explorer-island").is_some(),
            "the explorer island stays mounted while the collapse animation runs"
        );

        vcx.executor().advance_clock(Duration::from_millis(250));
        render_workspace(vcx);
        assert!(
            workspace.read_with(vcx, |this, _| {
                this.sidebar_collapsed && !this.sidebar_animating_collapse
            }),
            "the sidebar settles into the fully collapsed state"
        );
        assert!(
            vcx.debug_bounds("explorer-island").is_none(),
            "the fully collapsed sidebar removes the explorer island"
        );
        assert!(
            vcx.debug_bounds("rail-island").is_none() && vcx.debug_bounds("sidebar-rail").is_none(),
            "no collapsed sidebar rail is rendered"
        );
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island stays painted");
        let left_gap = (center.left() - explorer_left).as_f32();
        assert!(
            left_gap.abs() <= 1.0,
            "the collapsed center starts at the outer gutter instead of a rail, got {left_gap}px"
        );

        vcx.update(|window, cx| {
            window.dispatch_action(Box::new(ToggleSidebar), cx);
        });
        render_workspace(vcx);
        assert!(
            workspace.read_with(vcx, |this, _| {
                !this.sidebar_collapsed && this.sidebar_animating_expand
            }),
            "ToggleSidebar enters the expanding animation state"
        );
        assert!(
            vcx.debug_bounds("explorer-island").is_some(),
            "the explorer island returns while the expand animation runs"
        );

        vcx.executor().advance_clock(Duration::from_millis(250));
        render_workspace(vcx);
        assert!(
            workspace.read_with(vcx, |this, _| {
                !this.sidebar_collapsed && !this.sidebar_animating_expand
            }),
            "the sidebar settles back into the expanded state"
        );
        let explorer = vcx
            .debug_bounds("explorer-island")
            .expect("the explorer island is restored");
        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island stays painted");
        let gap = (center.left() - explorer.right()).as_f32();
        assert!(
            (gap - 6.0).abs() <= 1.0,
            "the restored explorer-to-center gutter must be ~6px, got {gap}px (explorer {explorer:?}, center {center:?})"
        );
    }

    fn render_workspace(vcx: &mut VisualTestContext) {
        vcx.run_until_parked();
        for _ in 0..3 {
            vcx.update(|window, cx| window.render_frame(cx));
            vcx.run_until_parked();
        }
    }

    /// Advances past the Copilot island toggle animation and renders the settled layout.
    fn settle_copilot_animation(vcx: &mut VisualTestContext) {
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        vcx.run_until_parked();
        render_workspace(vcx);
    }

    #[gpui_kit::test]
    fn copilot_island_toggles_with_gutter_persists_and_closes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let store = Arc::new(SessionStore::new(path));
        let profile = test_profile("local");
        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![profile],
            Some(store.clone()),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });

        vcx.update(|window, cx| {
            window.dispatch_action(Box::new(ToggleCopilot), cx);
        });
        settle_copilot_animation(vcx);
        assert!(workspace.read_with(vcx, |this, _| this.copilot_open));

        let center = vcx
            .debug_bounds("center-island")
            .expect("the center island stays painted");
        let copilot = vcx
            .debug_bounds("copilot-island")
            .expect("the Copilot island is painted");
        let gap = (copilot.left() - center.right()).as_f32();
        assert!(
            (gap - 6.0).abs() <= 1.0,
            "the center-to-Copilot gutter must be ~6px, got {gap}px (center {center:?}, copilot {copilot:?})"
        );

        let snapshot = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        assert_eq!(
            snapshot.copilot,
            SavedCopilot {
                open: true,
                width: 400.0,
            }
        );
        let json = serde_json::to_string(&snapshot).expect("encode session");
        let decoded: WorkspaceSession = serde_json::from_str(&json).expect("decode session");
        assert_eq!(decoded.copilot, snapshot.copilot);
        workspace.read_with(vcx, |this, cx| this.flush_session(cx));
        let loaded = store.load();
        match loaded {
            LoadOutcome::Loaded(saved) => {
                assert_eq!(saved.copilot, snapshot.copilot);
            }
            other => panic!("expected a saved session, got {other:?}"),
        }

        vcx.update(|window, cx| {
            window.click("copilot-close", cx);
        });
        render_workspace(vcx);
        assert!(
            !workspace.read_with(vcx, |this, _| this.copilot_open),
            "the close button emits CloseRequested and closes the island"
        );
        assert!(
            vcx.debug_bounds("copilot-island").is_some(),
            "the Copilot island stays mounted while its closing animation runs"
        );
        settle_copilot_animation(vcx);
        assert!(vcx.debug_bounds("copilot-island").is_none());
        assert!(vcx.debug_bounds("center-island").is_some());
        let closed = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        assert_eq!(
            closed.copilot,
            SavedCopilot {
                open: false,
                width: 400.0,
            }
        );
    }

    #[gpui_kit::test]
    fn saved_copilot_island_restores_open_with_its_width(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("workspace_state.json");
        let session = WorkspaceSession {
            copilot: SavedCopilot {
                open: true,
                width: 480.0,
            },
            ..WorkspaceSession::default()
        };
        SessionStore::new(path.clone())
            .save(1, &session)
            .expect("seed session");
        let store = Arc::new(SessionStore::new(path));
        let profile = test_profile("local");
        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![profile],
            Some(store),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        render_workspace(vcx);

        assert!(workspace.read_with(vcx, |this, _| this.copilot_open));
        assert_eq!(
            workspace.read_with(vcx, |this, _| f32::from(this.copilot_width)),
            480.0
        );
        assert!(vcx.debug_bounds("copilot-island").is_some());
    }

    #[gpui_kit::test]
    fn copilot_run_sql_opens_new_console_when_existing_editor_has_sql(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let counters = Arc::new(SqlCounters::default());
        let ai = Arc::new(crate::test_support::TestAiAssistant::new());
        let (workspace, vcx) = build_workspace_with_ai(cx, vec![profile], None, counters, ai);
        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        let original = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(id)
                    .map(|entry| entry.value.panel.clone())
            })
            .expect("console opened");
        vcx.update(|window, cx| {
            original.update(cx, |panel, cx| {
                panel.insert_text("SELECT existing", window, cx);
            });
        });
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| {
                this.on_copilot_event(
                    crate::copilot::CopilotEvent::RunSql {
                        connection: id,
                        database: None,
                        sql: "SELECT proposed".to_string(),
                    },
                    window,
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        let consoles = workspace.read_with(vcx, |this, cx| {
            this.consoles
                .iter()
                .map(|entry| {
                    let panel = entry.value.panel.clone();
                    let text = match panel.read(cx).saved_tab(cx) {
                        SavedTab::Sql { text, .. } => text,
                        other => panic!("expected SQL tab, got {other:?}"),
                    };
                    (panel.entity_id(), text)
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(consoles.len(), 2, "a second console must be opened");
        let original_id = original.entity_id();
        assert_eq!(
            consoles
                .iter()
                .find(|(entity_id, _)| *entity_id == original_id)
                .map(|(_, text)| text.as_str()),
            Some("SELECT existing"),
            "the user's existing editor SQL must not be overwritten"
        );
        assert!(
            consoles
                .iter()
                .any(|(entity_id, text)| *entity_id != original_id && text == "SELECT proposed"),
            "the proposed SQL must open in the new console"
        );
    }

    #[gpui_kit::test]
    fn copilot_run_proposal_on_writable_prod_routes_through_sql_panel_confirmation(
        cx: &mut TestAppContext,
    ) {
        let counters = Arc::new(SqlCounters::default());
        let mut prod = test_profile("prod");
        prod.environment = Environment::Prod;
        prod.read_only = false;
        prod.database = Some("postgres".to_string());
        let ai = Arc::new(crate::test_support::TestAiAssistant::new());
        let sql = "DELETE FROM characters;".to_string();
        ai.set_agent_proposals(vec![SqlProposal {
            connection: prod.id,
            database: Some("postgres".to_string()),
            dialect: Dialect::Postgres,
            sql: sql.clone(),
            explanation: "Cleanup".to_string(),
            verification: SqlVerification::Verified,
        }]);
        let (workspace, vcx) =
            build_workspace_with_ai(cx, vec![prod.clone()], None, counters.clone(), ai);
        open_new_console(&workspace, vcx, prod.id, Some("postgres".to_string()));
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(prod.id) == ConnectionStatus::Ready
            })
        });
        workspace.update(vcx, |this, cx| this.toggle_copilot(cx));
        settle_copilot_animation(vcx);

        let copilot = workspace.read_with(vcx, |this, _| this.copilot());
        vcx.update(|window, cx| {
            copilot.update(cx, |panel, cx| {
                panel.launch_with_prompt("Delete stale characters".to_string(), None, window, cx);
            });
        });
        settle(vcx, |vcx| {
            copilot.read_with(vcx, |panel, _| {
                !panel.is_running()
                    && panel.turns().iter().any(|turn| {
                        matches!(
                            turn,
                            crate::copilot::CopilotTurn::Assistant { proposals, .. }
                                if !proposals.is_empty()
                        )
                    })
            })
        });
        render_workspace(vcx);
        assert!(vcx.debug_bounds("copilot-sql-run-1-0").is_some());

        let run_bounds = vcx
            .debug_bounds("copilot-sql-run-1-0")
            .expect("the proposal Run button is painted");
        vcx.simulate_click(run_bounds.center(), gpui_kit::Modifiers::default());
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("prod-query-confirm-dialog").is_some(),
            "running a write proposal on writable Prod must open the confirmation dialog"
        );
        assert_eq!(
            counters.executes(),
            0,
            "the production write must never execute before confirmation"
        );
        let panel = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(prod.id)
                    .map(|entry| entry.value.panel.clone())
            })
            .expect("a SQL console exists for the proposal");
        panel.read_with(vcx, |panel, cx| match panel.saved_tab(cx) {
            SavedTab::Sql { text, .. } => assert_eq!(text, sql),
            other => panic!("expected a SQL tab, got {other:?}"),
        });
    }

    fn wait_for_copilot_prompt(
        copilot: &Entity<crate::copilot::CopilotPanel>,
        vcx: &mut VisualTestContext,
        prefix: &str,
    ) {
        settle(vcx, |vcx| {
            copilot.read_with(vcx, |panel, _| {
                !panel.is_running()
                    && panel.turns().iter().any(|turn| {
                        matches!(
                            turn,
                            crate::copilot::CopilotTurn::User { text } if text.starts_with(prefix)
                        )
                    })
            })
        });
    }

    #[gpui_kit::test]
    fn quick_action_buttons_open_copilot_and_launch_prompts(cx: &mut TestAppContext) {
        let dev = test_profile("local");
        let queue = test_service_profile("broker", ServiceKind::RabbitMq, Environment::Dev);
        let jenkins = test_service_profile("ci", ServiceKind::Jenkins, Environment::Test);
        let kube = test_service_profile("cluster", ServiceKind::Kubernetes, Environment::Test);
        let ai = Arc::new(crate::test_support::TestAiAssistant::new());
        let (workspace, vcx) = build_workspace_with_ai(
            cx,
            vec![dev.clone(), queue.clone(), jenkins.clone(), kube.clone()],
            None,
            Arc::new(SqlCounters::default()),
            ai,
        );
        let copilot = workspace.read_with(vcx, |this, _| this.copilot());

        // RabbitMQ queue panel: select the queue, then click "Investigate Queue".
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenConsole {
                connection_id: queue.id,
                database: None,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connection_panels
                    .get(&queue.id)
                    .is_some_and(|tab| match &tab.panel {
                        OpenPanel::Queue(panel) => panel.read(cx).queue_len() > 0,
                        _ => false,
                    })
            })
        });
        render_workspace(vcx);
        vcx.update(|window, cx| {
            window.click(("queue-row", 0usize), cx);
        });
        render_workspace(vcx);
        assert!(vcx.debug_bounds("queue-investigate-ai").is_some());
        vcx.update(|window, cx| {
            window.click("queue-investigate-ai", cx);
        });
        render_workspace(vcx);
        assert!(workspace.read_with(vcx, |this, _| this.copilot_open));
        wait_for_copilot_prompt(&copilot, vcx, "Investigate why this queue");
        copilot.read_with(vcx, |panel, _| {
            assert_eq!(panel.environment(), Some(Environment::Dev));
        });

        // Jenkins CI/CD panel: select the job/build, then click the build investigation button.
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenConsole {
                connection_id: jenkins.id,
                database: None,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connection_panels
                    .get(&jenkins.id)
                    .is_some_and(|tab| match &tab.panel {
                        OpenPanel::CiCd(panel) => panel.read(cx).job_count() == 1,
                        _ => false,
                    })
            })
        });
        render_workspace(vcx);
        vcx.update(|window, cx| {
            window.click(("cicd-row", 0usize), cx);
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connection_panels
                    .get(&jenkins.id)
                    .is_some_and(|tab| match &tab.panel {
                        OpenPanel::CiCd(panel) => panel.read(cx).build_count() == 1,
                        _ => false,
                    })
            })
        });
        render_workspace(vcx);
        assert!(vcx.debug_bounds("cicd-investigate-build-ai").is_some());
        vcx.update(|window, cx| {
            window.click("cicd-investigate-build-ai", cx);
        });
        render_workspace(vcx);
        wait_for_copilot_prompt(&copilot, vcx, "Investigate why this Jenkins build failed");
        copilot.read_with(vcx, |panel, _| {
            assert_eq!(panel.environment(), Some(Environment::Test));
        });

        // Kubernetes resource viewer: open a Pod detail and click "Diagnose".
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenConsole {
                connection_id: kube.id,
                database: None,
            },
        );
        let kube_connections = workspace.read_with(vcx, |this, _| this.connections.clone());
        vcx.update(|_, cx| {
            kube_connections.update(cx, |manager, cx| manager.ensure_connected(kube.id, cx));
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(kube.id) == ConnectionStatus::Ready
            })
        });
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::InspectResource {
                connection_id: kube.id,
                reference: ResourceRef {
                    kind: ResourceKind::Pod,
                    namespace: Some("payments".to_string()),
                    name: "api-7d9f8c-x2k9p".to_string(),
                },
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| {
                this.resource_panels
                    .values()
                    .any(|tab| matches!(&tab.panel, OpenPanel::Resource(_)))
            })
        });
        render_workspace(vcx);
        assert!(vcx.debug_bounds("resource-diagnose-ai").is_some());
        vcx.update(|window, cx| {
            window.click("resource-diagnose-ai", cx);
        });
        render_workspace(vcx);
        wait_for_copilot_prompt(&copilot, vcx, "Diagnose this Kubernetes resource");

        // SQL console OpenCopilot event (the plan button itself is covered by SqlPanel tests).
        open_new_console(&workspace, vcx, dev.id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(dev.id) == ConnectionStatus::Ready
            })
        });
        let sql_panel = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(dev.id)
                    .map(|entry| entry.value.panel.clone())
            })
            .expect("SQL console opened");
        vcx.update(|_, cx| {
            sql_panel.update(cx, |_, cx| {
                cx.emit(crate::panels::SqlPanelEvent::OpenCopilot {
                    focus: AgentFocus::Sql {
                        connection: dev.id,
                        database: Some("postgres".to_string()),
                        sql: Some("SELECT * FROM orders".to_string()),
                        error: None,
                    },
                    prompt: Some(
                        "Analyze this SQL query and its execution plan for bottlenecks and suggest concrete index or query optimizations.".to_string(),
                    ),
                });
            });
        });
        render_workspace(vcx);
        wait_for_copilot_prompt(&copilot, vcx, "Analyze this SQL query");
        copilot.read_with(vcx, |panel, _| {
            assert_eq!(panel.environment(), Some(Environment::Dev));
        });
    }

    #[gpui_kit::test]
    fn show_routine_definition_opens_ddl_in_a_new_console_without_executing(
        cx: &mut TestAppContext,
    ) {
        let profile = test_profile("local");
        let id = profile.id;
        let counters = Arc::new(SqlCounters::default());
        let (workspace, vcx) = build_workspace_with(cx, vec![profile], None, counters.clone());

        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        let existing = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(id)
                    .map(|entry| entry.value.panel.clone())
            })
            .expect("existing console");

        let routine = RoutineRef {
            schema: Some("public".to_string()),
            name: "order_total".to_string(),
            kind: RoutineKind::Function,
            arguments: Some("p_order_id bigint".to_string()),
            return_type: Some("numeric".to_string()),
        };
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowRoutineDefinition {
                connection_id: id,
                database: None,
                routine,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.consoles.iter().count() == 2)
        });

        let console_text = |panel: &Entity<crate::panels::SqlPanel>,
                            vcx: &mut VisualTestContext| {
            panel.read_with(vcx, |panel, cx| match panel.saved_tab(cx) {
                crate::session::SavedTab::Sql { text, .. } => text,
                other => panic!("expected a SQL tab, got {other:?}"),
            })
        };
        let new_panel = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(id)
                    .map(|entry| entry.value.panel.clone())
            })
            .expect("new console");
        assert_ne!(new_panel, existing, "routine DDL opens a brand-new console");
        assert!(
            console_text(&new_panel, vcx).contains("CREATE FUNCTION public.order_total"),
            "the definition is written into the new console"
        );
        assert!(
            console_text(&existing, vcx).is_empty(),
            "the existing console is never overwritten"
        );
        assert_eq!(
            counters.executes(),
            0,
            "loading a routine definition never executes SQL"
        );

        let missing = RoutineRef {
            schema: Some("public".to_string()),
            name: "missing_routine".to_string(),
            kind: RoutineKind::Function,
            arguments: Some(String::new()),
            return_type: None,
        };
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::ShowRoutineDefinition {
                connection_id: id,
                database: None,
                routine: missing,
            },
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.consoles.iter().count() == 3)
        });
        let error_panel = workspace
            .read_with(vcx, |this, _| {
                this.consoles
                    .most_recent(id)
                    .map(|entry| entry.value.panel.clone())
            })
            .expect("error console");
        let error_text = console_text(&error_panel, vcx);
        assert!(
            error_text.starts_with("-- Failed to load routine definition:\n-- "),
            "{error_text:?}"
        );
        assert!(
            error_text.lines().all(|line| line.starts_with("-- ")),
            "every error line must be a SQL comment: {error_text:?}"
        );
        assert!(
            error_text.contains("Routine not found: public.missing_routine"),
            "{error_text:?}"
        );
        assert!(
            error_text.contains("-- Refresh the explorer"),
            "the second error line is prefixed too: {error_text:?}"
        );
        assert_eq!(
            counters.executes(),
            0,
            "a failed routine definition load still never executes SQL"
        );
    }

    fn mongo_tab_titles(workspace: &Entity<WorkspaceView>, cx: &VisualTestContext) -> Vec<String> {
        workspace.read_with(cx, |this, cx| {
            let mut titles: Vec<String> = this
                .mongo_panels
                .values()
                .filter_map(|tab| match &tab.panel {
                    OpenPanel::Mongo(panel) => {
                        panel.read(cx).tab_name(cx).map(|name| name.to_string())
                    }
                    _ => None,
                })
                .collect();
            titles.sort();
            titles
        })
    }

    #[gpui_kit::test]
    fn two_mongo_collection_tabs_open_independently_and_round_trip_the_session(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("temp dir");
        let session_path = dir.path().join("workspace_state.json");
        let restore_path = dir.path().join("restored_state.json");
        let mut profile = test_service_profile("catalog", ServiceKind::MongoDb, Environment::Dev);
        profile.database = Some("shop".to_string());
        profile.read_only = false;
        let id = profile.id;

        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![profile.clone()],
            Some(Arc::new(SessionStore::new(session_path))),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });

        let table = |name: &str, kind: &str| TableRef {
            schema: None,
            name: name.to_string(),
            kind: kind.to_string(),
            row_estimate: None,
        };
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("shop".to_string()),
                table: table("orders", "collection"),
            },
        );
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("shop".to_string()),
                table: table("customers", "collection"),
            },
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.mongo_panels.len()),
            2,
            "two collections on the same MongoDB connection open in two tabs"
        );
        assert_eq!(
            mongo_tab_titles(&workspace, vcx),
            vec!["customers".to_string(), "orders".to_string()]
        );
        let orders_panel_id = workspace.read_with(vcx, |this, cx| {
            this.mongo_panels
                .values()
                .find_map(|tab| match &tab.panel {
                    OpenPanel::Mongo(panel) if panel.read(cx).collection() == Some("orders") => {
                        Some(tab.panel_id())
                    }
                    _ => None,
                })
                .expect("orders collection tab")
        });

        // Reopening a collection focuses its existing tab instead of duplicating it.
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("shop".to_string()),
                table: table("orders", "collection"),
            },
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.mongo_panels.len()),
            2
        );
        assert_eq!(
            workspace.read_with(vcx, |this, cx| this.center_tabs(None, cx).1),
            Some(orders_panel_id)
        );

        let snapshot = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        let collections: Vec<Option<String>> = snapshot
            .tabs
            .iter()
            .map(|tab| match tab {
                SavedTab::Document { collection, .. } => collection.clone(),
                other => panic!("expected a MongoDB Document tab, got {other:?}"),
            })
            .collect();
        assert_eq!(
            collections,
            vec![Some("orders".to_string()), Some("customers".to_string())]
        );
        let encoded = serde_json::to_string(&snapshot).expect("encode session");
        let decoded: WorkspaceSession = serde_json::from_str(&encoded).expect("decode session");
        assert_eq!(decoded.tabs, snapshot.tabs);

        SessionStore::new(restore_path.clone())
            .save(1, &snapshot)
            .expect("seed restored session");
        let (restored, vcx) = build_workspace_with(
            cx,
            vec![profile.clone()],
            Some(Arc::new(SessionStore::new(restore_path))),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            restored.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        assert_eq!(
            restored.read_with(vcx, |this, _| this.mongo_panels.len()),
            2,
            "both collection tabs survive a session snapshot/restore round-trip"
        );
        assert_eq!(
            mongo_tab_titles(&restored, vcx),
            vec!["customers".to_string(), "orders".to_string()]
        );
        let restored_modes: Vec<MongoTabMode> = restored.read_with(vcx, |this, cx| {
            this.mongo_panels
                .values()
                .filter_map(|tab| match &tab.panel {
                    OpenPanel::Mongo(panel) => Some(panel.read(cx).mode()),
                    _ => None,
                })
                .collect()
        });
        assert_eq!(restored_modes.len(), 2);
        assert!(
            restored_modes
                .iter()
                .all(|mode| *mode == MongoTabMode::Find)
        );

        // Opening the connection again focuses an existing MongoDB tab.
        vcx.update(|window, cx| {
            restored.update(cx, |this, cx| this.open_connection(id, window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(
            restored.read_with(vcx, |this, _| this.mongo_panels.len()),
            2
        );
    }

    #[gpui_kit::test]
    fn mongodb_connection_opens_a_landing_tab_titled_with_the_connection(cx: &mut TestAppContext) {
        let mut profile = test_service_profile("catalog", ServiceKind::MongoDb, Environment::Dev);
        profile.database = Some("shop".to_string());
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);

        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.open_connection(id, window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.mongo_panels.len()),
            1
        );
        let (collection, title) = workspace.read_with(vcx, |this, cx| {
            this.mongo_panels
                .values()
                .find_map(|tab| match &tab.panel {
                    OpenPanel::Mongo(panel) => Some((
                        panel.read(cx).collection().map(str::to_string),
                        panel.read(cx).tab_name(cx).map(|name| name.to_string()),
                    )),
                    _ => None,
                })
                .expect("landing Mongo tab")
        });
        assert_eq!(collection, None);
        assert_eq!(title.as_deref(), Some("catalog"));

        // Opening the connection again focuses the landing tab and does not duplicate it.
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.open_connection(id, window, cx));
        });
        vcx.run_until_parked();
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.mongo_panels.len()),
            1
        );
    }

    #[gpui_kit::test]
    fn active_mongo_collection_tab_resolves_agent_focus_document(cx: &mut TestAppContext) {
        let mut profile = test_service_profile("catalog", ServiceKind::MongoDb, Environment::Dev);
        profile.database = Some("shop".to_string());
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        emit_explorer_event(
            &workspace,
            vcx,
            ExplorerEvent::OpenTable {
                connection_id: id,
                database: Some("shop".to_string()),
                table: TableRef {
                    schema: None,
                    name: "orders".to_string(),
                    kind: "collection".to_string(),
                    row_estimate: None,
                },
            },
        );
        let panel_id = workspace.read_with(vcx, |this, cx| {
            this.mongo_panels
                .values()
                .find_map(|tab| match &tab.panel {
                    OpenPanel::Mongo(panel) if panel.read(cx).collection() == Some("orders") => {
                        Some(tab.panel_id())
                    }
                    _ => None,
                })
                .expect("orders tab")
        });
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.select_dock_panel(panel_id, window, cx));
        });
        vcx.run_until_parked();
        let (environment, connection, database, focus) =
            workspace.read_with(vcx, |this, cx| this.active_copilot_context(cx));
        assert_eq!(environment, Some(Environment::Dev));
        assert_eq!(connection, Some(id));
        assert_eq!(database.as_deref(), Some("shop"));
        assert_eq!(
            focus,
            Some(AgentFocus::Document {
                connection: id,
                database: Some("shop".to_string()),
                collection: Some("orders".to_string()),
            })
        );
    }

    fn open_terminal_event(
        workspace: &Entity<WorkspaceView>,
        vcx: &mut VisualTestContext,
        connection_id: Uuid,
        namespace: Option<&str>,
        external: bool,
    ) {
        emit_explorer_event(
            workspace,
            vcx,
            ExplorerEvent::OpenTerminal {
                connection_id,
                namespace: namespace.map(str::to_string),
                external,
            },
        );
    }

    fn wait_for_running_terminal(workspace: &Entity<WorkspaceView>, vcx: &mut VisualTestContext) {
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.terminal_panels.len() == 1
                    && this.terminal_panels.values().all(|tab| {
                        matches!(
                            &tab.panel,
                            OpenPanel::Terminal(panel)
                                if matches!(panel.read(cx).state(), K8sTerminalState::Running)
                        )
                    })
            })
        });
    }

    #[gpui_kit::test]
    fn read_only_kubernetes_terminal_opens_blocked_and_never_spawns(cx: &mut TestAppContext) {
        let profile = test_kube_profile("ro-cluster", Environment::Prod, true);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        let (backend, spawns, _shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.terminal_panels.len() == 1)
        });
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            0,
            "a read-only Kubernetes connection must never spawn a terminal session"
        );

        let (state, title) = workspace.read_with(vcx, |this, cx| {
            let tab = this.terminal_panels.values().next().expect("terminal tab");
            let OpenPanel::Terminal(panel) = &tab.panel else {
                panic!("expected terminal panel");
            };
            let panel = panel.read(cx);
            (
                panel.state().clone(),
                panel.tab_name(cx).map(|name| name.to_string()),
            )
        });
        match state {
            K8sTerminalState::Blocked(reason) => {
                assert!(reason.contains("Read-Only"), "{reason}");
                assert!(reason.contains("Turn it off"), "{reason}");
            }
            other => panic!("expected Blocked state, got {other:?}"),
        }
        assert_eq!(title.as_deref(), Some("ro-cluster"));

        render_workspace(vcx);
        assert!(
            vcx.update(|window, _| window.find("k8s-terminal-edit-connection").visible()),
            "the blocked terminal offers Edit Connection"
        );
        click_debug_id(vcx, "k8s-terminal-edit-connection");
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("connection-dialog").is_some(),
            "Edit Connection is wired to the connection edit dialog"
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
    }

    #[gpui_kit::test]
    fn terminal_restart_uses_fresh_shell_context_after_profile_edit(cx: &mut TestAppContext) {
        let profile = test_kube_profile("dev-cluster", Environment::Dev, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile.clone()]);
        let (backend, spawns, shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend.clone(), Arc::new(NoopLauncher));

        // No explicit namespace override: the namespace resolves from `profile.database`.
        open_terminal_event(&workspace, vcx, id, None, false);
        wait_for_running_terminal(&workspace, vcx);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        let first = backend.captured();
        assert_eq!(first.len(), 1);
        assert!(first[0].title.contains("prod-cluster"), "{:?}", first[0]);
        assert!(first[0].title.contains("payments"), "{:?}", first[0]);
        let first_config = first[0].kubeconfig.as_deref().expect("first kubeconfig");
        assert!(
            first_config.contains("\"context\":\"prod-cluster\""),
            "{first_config}"
        );
        assert!(
            first_config.contains("\"namespace\":\"payments\""),
            "{first_config}"
        );

        // Edit context, namespace and environment; the panel stops its old shell immediately.
        let mut edited = profile;
        edited.auth = AuthMethod::Kubeconfig {
            path: None,
            context: "staging-cluster".to_string(),
        };
        edited.database = Some("billing".to_string());
        edited.environment = Environment::Prod;
        save_profile_from_model(&workspace, vcx, edited);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles.read(cx).profile(id).is_some_and(|profile| {
                    profile.environment == Environment::Prod
                        && profile.database.as_deref() == Some("billing")
                }) && this.terminal_panels.values().all(|tab| match &tab.panel {
                    OpenPanel::Terminal(panel) => {
                        let panel = panel.read(cx);
                        panel.profile().environment == Environment::Prod
                            && panel.profile().database.as_deref() == Some("billing")
                    }
                    _ => false,
                })
            })
        });
        settle(vcx, |_| shutdowns.load(Ordering::SeqCst) >= 1);

        render_workspace(vcx);
        click_debug_id(vcx, "k8s-terminal-restart");
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("prod-query-confirm-dialog").is_some(),
            "restarting on Production after an environment edit re-runs the safety gate"
        );
        click_debug_id(vcx, "prod-query-confirm");
        render_workspace(vcx);
        click_debug_id(vcx, "prod-query-execute");
        settle(vcx, |vcx| {
            spawns.load(Ordering::SeqCst) == 2
                && workspace.read_with(vcx, |this, cx| {
                    this.terminal_panels.len() == 1
                        && this.terminal_panels.values().all(|tab| match &tab.panel {
                            OpenPanel::Terminal(panel) => {
                                matches!(panel.read(cx).state(), K8sTerminalState::Running)
                            }
                            _ => false,
                        })
                })
        });

        let captured = backend.captured();
        assert_eq!(captured.len(), 2);
        let second = &captured[1];
        assert!(second.title.contains("staging-cluster"), "{:?}", second);
        assert!(second.title.contains("billing"), "{:?}", second);
        assert!(!second.title.contains("prod-cluster"), "{:?}", second);
        assert!(!second.title.contains("payments"), "{:?}", second);
        let kubeconfig = second.kubeconfig.as_deref().expect("fresh kubeconfig");
        assert!(
            kubeconfig.contains("\"context\":\"staging-cluster\""),
            "{kubeconfig}"
        );
        assert!(
            kubeconfig.contains("\"namespace\":\"billing\""),
            "{kubeconfig}"
        );
        assert!(
            kubeconfig.contains("\"environment\":\"Prod\""),
            "{kubeconfig}"
        );
        assert!(
            second.env.iter().any(|(key, _)| key == "KUBECONFIG"),
            "the restarted shell must receive the fresh KUBECONFIG path"
        );
    }

    #[gpui_kit::test]
    fn blocked_read_only_terminal_restarts_cleanly_after_read_only_is_disabled(
        cx: &mut TestAppContext,
    ) {
        let profile = test_kube_profile("ro-cluster", Environment::Dev, true);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile.clone()]);
        let (backend, spawns, _shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend.clone(), Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, None, false);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.terminal_panels.len() == 1)
        });
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            0,
            "the blocked read-only terminal must not spawn"
        );

        let mut updated = profile;
        updated.read_only = false;
        save_profile_from_model(&workspace, vcx, updated);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles
                    .read(cx)
                    .profile(id)
                    .is_some_and(|profile| !profile.read_only)
                    && this.terminal_panels.values().all(|tab| match &tab.panel {
                        OpenPanel::Terminal(panel) => !panel.read(cx).profile().read_only,
                        _ => false,
                    })
            })
        });

        render_workspace(vcx);
        click_debug_id(vcx, "k8s-terminal-restart");
        settle(vcx, |vcx| {
            spawns.load(Ordering::SeqCst) == 1
                && workspace.read_with(vcx, |this, cx| {
                    this.terminal_panels.len() == 1
                        && this.terminal_panels.values().all(|tab| match &tab.panel {
                            OpenPanel::Terminal(panel) => {
                                matches!(panel.read(cx).state(), K8sTerminalState::Running)
                            }
                            _ => false,
                        })
                })
        });

        let captured = backend.captured();
        assert_eq!(captured.len(), 1);
        let kubeconfig = captured[0].kubeconfig.as_deref().expect("fresh kubeconfig");
        assert!(
            !kubeconfig.is_empty(),
            "restart after disabling read-only must build a real non-empty ShellContext"
        );
        assert!(
            kubeconfig.contains("\"context\":\"prod-cluster\""),
            "{kubeconfig}"
        );
        assert!(
            kubeconfig.contains("\"namespace\":\"payments\""),
            "{kubeconfig}"
        );
        assert!(
            captured[0].env.iter().any(|(key, _)| key == "KUBECONFIG"),
            "the spawned shell must receive KUBECONFIG"
        );
    }

    #[gpui_kit::test]
    fn writable_prod_kubernetes_terminal_requires_confirmation_every_time(cx: &mut TestAppContext) {
        let profile = test_kube_profile("prod-cluster", Environment::Prod, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        let (backend, spawns, _shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("prod-query-confirm-dialog").is_some(),
            "writable Prod shell must open the production confirmation"
        );
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            0,
            "nothing spawns while the confirmation is open"
        );

        click_debug_id(vcx, "prod-query-cancel");
        render_workspace(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        assert_eq!(spawns.load(Ordering::SeqCst), 0);
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.terminal_panels.len()),
            0
        );

        // Second request must require confirmation again, not reuse the previous approval.
        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        render_workspace(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        click_debug_id(vcx, "prod-query-confirm");
        render_workspace(vcx);
        click_debug_id(vcx, "prod-query-execute");
        wait_for_running_terminal(&workspace, vcx);
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            1,
            "confirming the production shell opens exactly one session"
        );
        let title = workspace.read_with(vcx, |this, cx| {
            this.terminal_panels
                .values()
                .next()
                .and_then(|tab| match &tab.panel {
                    OpenPanel::Terminal(panel) => {
                        panel.read(cx).tab_name(cx).map(|name| name.to_string())
                    }
                    _ => None,
                })
        });
        assert_eq!(title.as_deref(), Some("prod-cluster"));
    }

    #[gpui_kit::test]
    fn mutating_profile_to_read_only_while_confirm_open_cancels_terminal_spawn(
        cx: &mut TestAppContext,
    ) {
        let profile = test_kube_profile("prod-cluster", Environment::Prod, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile.clone()]);
        let (backend, spawns, _shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        render_workspace(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());

        let mut read_only = profile.clone();
        read_only.read_only = true;
        save_profile_from_model(&workspace, vcx, read_only);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles
                    .read(cx)
                    .profile(id)
                    .is_some_and(|profile| profile.read_only)
            })
        });

        click_debug_id(vcx, "prod-query-confirm");
        render_workspace(vcx);
        click_debug_id(vcx, "prod-query-execute");
        render_workspace(vcx);
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            0,
            "becoming read-only while confirming must cancel the shell spawn"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.terminal_panels.len()),
            0
        );
    }

    #[gpui_kit::test]
    fn mutating_profile_host_while_confirm_open_cancels_terminal_spawn(cx: &mut TestAppContext) {
        let profile = test_kube_profile("prod-cluster", Environment::Prod, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile.clone()]);
        let (backend, spawns, _shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        render_workspace(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());

        let mut moved = profile.clone();
        moved.host = "other-cluster.example".to_string();
        save_profile_from_model(&workspace, vcx, moved);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.profiles
                    .read(cx)
                    .profile(id)
                    .is_some_and(|profile| profile.host == "other-cluster.example")
            })
        });

        click_debug_id(vcx, "prod-query-confirm");
        render_workspace(vcx);
        click_debug_id(vcx, "prod-query-execute");
        render_workspace(vcx);
        assert_eq!(
            spawns.load(Ordering::SeqCst),
            0,
            "changing the endpoint while confirming must cancel the shell spawn"
        );
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.terminal_panels.len()),
            0
        );
    }

    #[gpui_kit::test]
    fn closing_terminal_tab_and_deleting_profile_shut_down_the_session(cx: &mut TestAppContext) {
        let profile = test_kube_profile("dev-cluster", Environment::Dev, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile.clone()]);
        let (backend, spawns, shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        wait_for_running_terminal(&workspace, vcx);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);

        let panel_id = workspace.read_with(vcx, |this, _| {
            this.terminal_panels
                .values()
                .next()
                .expect("terminal tab")
                .panel_id()
        });
        vcx.update(|window, cx| {
            workspace.update(cx, |this, cx| this.close_tab(panel_id, window, cx));
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.terminal_panels.is_empty())
        });
        settle(vcx, |_| shutdowns.load(Ordering::SeqCst) >= 1);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);

        // Opening another terminal and deleting the profile also stops its session.
        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        wait_for_running_terminal(&workspace, vcx);
        assert_eq!(spawns.load(Ordering::SeqCst), 2);

        vcx.update(|_, cx| {
            workspace.update(cx, |this, cx| {
                this.profiles
                    .update(cx, |model, cx| model.delete(id, cx).detach());
            });
        });
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.terminal_panels.is_empty() && this.profiles.read(cx).profile(id).is_none()
            })
        });
        settle(vcx, |_| shutdowns.load(Ordering::SeqCst) >= 2);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 2);
    }

    #[gpui_kit::test]
    fn simulated_demo_skips_the_prod_gate_and_disables_external_launch(cx: &mut TestAppContext) {
        let profile = test_kube_profile("prod-cluster", Environment::Prod, true);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        let (backend, spawns, _shutdowns) = TrackingBackend::new(true);
        let launches = Arc::new(AtomicUsize::new(0));
        install_terminal_services(
            vcx,
            backend,
            Arc::new(CountingLauncher {
                launches: launches.clone(),
            }),
        );

        // External launch stays disabled in simulated demo mode.
        open_terminal_event(&workspace, vcx, id, Some("payments"), true);
        vcx.run_until_parked();
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("prod-query-confirm-dialog").is_none(),
            "simulated demo skips the production confirmation"
        );
        assert_eq!(launches.load(Ordering::SeqCst), 0);
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.terminal_panels.len()),
            0
        );

        // Embedded demo shell skips the read-only/prod gate because nothing real runs.
        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        wait_for_running_terminal(&workspace, vcx);
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
    }

    #[gpui_kit::test]
    fn external_prod_terminal_requires_confirmation_and_cancel_launches_nothing(
        cx: &mut TestAppContext,
    ) {
        let profile = test_kube_profile("prod-cluster", Environment::Prod, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        let (backend, _spawns, _shutdowns) = TrackingBackend::new(false);
        let launches = Arc::new(AtomicUsize::new(0));
        install_terminal_services(
            vcx,
            backend,
            Arc::new(CountingLauncher {
                launches: launches.clone(),
            }),
        );

        open_terminal_event(&workspace, vcx, id, Some("payments"), true);
        render_workspace(vcx);
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        assert_eq!(launches.load(Ordering::SeqCst), 0);
        click_debug_id(vcx, "prod-query-cancel");
        render_workspace(vcx);
        assert_eq!(launches.load(Ordering::SeqCst), 0);

        open_terminal_event(&workspace, vcx, id, Some("payments"), true);
        render_workspace(vcx);
        click_debug_id(vcx, "prod-query-confirm");
        render_workspace(vcx);
        click_debug_id(vcx, "prod-query-execute");
        settle(vcx, |_| launches.load(Ordering::SeqCst) == 1);
        assert_eq!(launches.load(Ordering::SeqCst), 1);
        assert_eq!(
            workspace.read_with(vcx, |this, _| this.terminal_panels.len()),
            0,
            "an external terminal does not open an embedded tab"
        );
    }

    #[gpui_kit::test]
    fn close_tab_action_asks_before_it_ends_a_running_shell(cx: &mut TestAppContext) {
        use gpui_kit::component::WindowExt as _;

        let profile = test_kube_profile("dev-cluster", Environment::Dev, false);
        let id = profile.id;
        let sql = test_profile("local");
        let sql_id = sql.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile, sql]);
        // Focus events only reach an active window.
        vcx.update(|window, _| window.activate_window());
        let (backend, _spawns, shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));
        open_new_console(&workspace, vcx, sql_id, None);
        render_workspace(vcx);
        let console = workspace
            .read_with(vcx, |this, cx| this.center_tabs(None, cx).1)
            .expect("console tab");
        open_terminal_event(&workspace, vcx, id, None, false);
        wait_for_running_terminal(&workspace, vcx);
        render_workspace(vcx);
        workspace.update_in(vcx, |this, window, cx| this.select_tab(1, window, cx));
        render_workspace(vcx);

        let terminals = |vcx: &mut VisualTestContext| {
            workspace.read_with(vcx, |this, _| this.terminal_panels.len())
        };
        let press_close = |vcx: &mut VisualTestContext| {
            vcx.update(|window, cx| window.dispatch_action(Box::new(CloseTab), cx));
            render_workspace(vcx);
        };
        let asks =
            |vcx: &mut VisualTestContext| vcx.update(|window, cx| window.has_active_dialog(cx));

        press_close(vcx);
        press_close(vcx);
        assert!(asks(vcx));
        assert_eq!(terminals(vcx), 1);
        vcx.simulate_keystrokes("escape");
        render_workspace(vcx);
        assert!(!asks(vcx), "one dialog is open at most");
        assert_eq!(terminals(vcx), 1);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 0);

        press_close(vcx);
        assert!(asks(vcx));
        vcx.simulate_keystrokes("enter");
        render_workspace(vcx);
        assert_eq!(terminals(vcx), 0);
        settle(vcx, |_| shutdowns.load(Ordering::SeqCst) == 1);
        assert_console_in_use(&workspace, vcx, console);
    }

    #[gpui_kit::test]
    fn multiple_terminal_tabs_get_connection_names_and_ordinals(cx: &mut TestAppContext) {
        let profile = test_kube_profile("dev-cluster", Environment::Dev, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace(cx, vec![profile]);
        let (backend, spawns, _shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.terminal_panels.len() == 1)
        });
        open_terminal_event(&workspace, vcx, id, Some("team-b"), false);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.terminal_panels.len() == 2)
        });
        let mut titles: Vec<String> = workspace.read_with(vcx, |this, cx| {
            this.terminal_panels
                .values()
                .filter_map(|tab| match &tab.panel {
                    OpenPanel::Terminal(panel) => {
                        panel.read(cx).tab_name(cx).map(|name| name.to_string())
                    }
                    _ => None,
                })
                .collect()
        });
        titles.sort();
        assert_eq!(
            titles,
            vec!["dev-cluster".to_string(), "dev-cluster (2)".to_string()]
        );
        settle(vcx, |_| spawns.load(Ordering::SeqCst) == 2);
    }

    #[gpui_kit::test]
    fn update_restart_confirmation_when_connection_is_live(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let id = profile.id;
        let fake = FakeUpdateService::new();
        fake.set_apply_result(Ok(AppliedUpdate::Restart {
            executable: PathBuf::from("/opt/kestrel/kestrel"),
        }));
        let services = UpdateServices {
            service: fake.clone(),
            restart_args: vec!["--profile".to_string(), "work".to_string()],
        };
        let (workspace, vcx) = build_workspace_with_update_services(cx, profile, services);
        open_new_console(&workspace, vcx, id, None);
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, cx| {
                this.connections.read(cx).status(id) == ConnectionStatus::Ready
            })
        });
        prepare_ready_workspace_update(&workspace, vcx, &fake);
        render_workspace(vcx);
        assert!(vcx.debug_bounds("update-pill").is_some());
        let mut restart = vcx.cx.expect_restart();

        click_debug_id(vcx, "update-pill");
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("update-restart-confirm").is_some(),
            "restarting with a live connection must open the confirmation dialog"
        );
        assert_eq!(fake.apply_calls(), 0);

        click_debug_id(vcx, "update-restart-cancel");
        render_workspace(vcx);
        assert!(vcx.debug_bounds("update-restart-confirm").is_none());
        assert_eq!(fake.apply_calls(), 0);
        assert!(workspace.read_with(vcx, |this, cx| {
            matches!(
                this.update_model.read(cx).state(),
                UpdateState::Ready { .. }
            )
        }));

        click_debug_id(vcx, "update-pill");
        render_workspace(vcx);
        assert!(vcx.debug_bounds("update-restart-confirm").is_some());
        click_debug_id(vcx, "update-restart-confirm");
        let mut captured = None;
        for _ in 0..600 {
            vcx.run_until_parked();
            if fake.apply_calls() >= 1 {
                match restart.try_recv() {
                    Ok(Some(value)) => {
                        captured = Some(value);
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                    Err(error) => panic!("restart channel closed: {error}"),
                }
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let (path, args) = captured.expect("confirming must apply the update and restart");
        assert_eq!(path, Some(PathBuf::from("/opt/kestrel/kestrel")));
        assert_eq!(
            args,
            vec![
                std::ffi::OsString::from("--profile"),
                std::ffi::OsString::from("work"),
            ]
        );
        assert_eq!(fake.apply_calls(), 1);
    }

    #[gpui_kit::test]
    fn update_restart_applies_directly_without_live_connections(cx: &mut TestAppContext) {
        let profile = test_profile("local");
        let fake = FakeUpdateService::new();
        fake.set_apply_result(Ok(AppliedUpdate::Restart {
            executable: PathBuf::from("/opt/kestrel/kestrel"),
        }));
        let services = UpdateServices {
            service: fake.clone(),
            restart_args: Vec::new(),
        };
        let (workspace, vcx) = build_workspace_with_update_services(cx, profile, services);
        prepare_ready_workspace_update(&workspace, vcx, &fake);
        render_workspace(vcx);
        let mut restart = vcx.cx.expect_restart();

        click_debug_id(vcx, "update-pill");
        render_workspace(vcx);
        assert!(
            vcx.debug_bounds("update-restart-confirm").is_none(),
            "no live connection means no confirmation dialog"
        );
        let mut captured = None;
        for _ in 0..600 {
            vcx.run_until_parked();
            match restart.try_recv() {
                Ok(Some(value)) => {
                    captured = Some(value);
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(error) => panic!("restart channel closed: {error}"),
            }
        }
        let (path, args) = captured.expect("the update must apply directly");
        assert_eq!(path, Some(PathBuf::from("/opt/kestrel/kestrel")));
        assert!(args.is_empty());
        assert_eq!(fake.apply_calls(), 1);
    }

    #[gpui_kit::test]
    fn terminal_tabs_are_never_saved_in_the_session_snapshot(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = Arc::new(SessionStore::new(dir.path().join("workspace_state.json")));
        let profile = test_kube_profile("dev-cluster", Environment::Dev, false);
        let id = profile.id;
        let (workspace, vcx) = build_workspace_with(
            cx,
            vec![profile],
            Some(store.clone()),
            Arc::new(SqlCounters::default()),
        );
        settle(vcx, |vcx| {
            workspace.read_with(vcx, |this, _| this.session_phase == SessionPhase::Active)
        });
        let (backend, _spawns, _shutdowns) = TrackingBackend::new(false);
        install_terminal_services(vcx, backend, Arc::new(NoopLauncher));

        open_terminal_event(&workspace, vcx, id, Some("payments"), false);
        wait_for_running_terminal(&workspace, vcx);

        let snapshot = workspace.read_with(vcx, |this, cx| this.snapshot_session(cx));
        assert!(
            snapshot.tabs.is_empty(),
            "terminal tabs must be excluded from the session snapshot: {:?}",
            snapshot.tabs
        );
        workspace.read_with(vcx, |this, cx| this.flush_session(cx));
        match store.load() {
            LoadOutcome::Loaded(saved) => assert!(
                saved.tabs.is_empty(),
                "the persisted session must not contain terminal tabs"
            ),
            other => panic!("expected loaded session, got {other:?}"),
        }
    }
}
