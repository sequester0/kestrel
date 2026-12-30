//! MongoDB collection browser, aggregation pipeline runner and document editor.
//!
//! The panel borrows the [`DocumentProvider`] capability from [`ConnectionManager`] and never
//! opens a MongoDB connection itself. Every asynchronous operation is guarded by a sequence
//! counter, and cancelled finds/aggregations use a [`CancellationToken`]. Write operations are
//! validated locally, gated by read-only state and environment confirmation dialogs, and always
//! re-validate the captured target (profile, collection, generation) before touching the server.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::table::{DataTable, TableEvent};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IndexPath, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AgentFocus, AuthMethod, CancellationToken, CellValue, CollectionType, ColumnMeta,
    ConnectionProfile, CoreError, DocumentAggregateRequest, DocumentFindRequest, DocumentPage,
    DocumentRow, Environment, ServiceKind, TabularResult, TlsMode, pipeline_is_write,
};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::{ConnectionEvent, ConnectionManager, ConnectionStatus};
use crate::env_style;
use crate::icons::{Lucide, service_brand_icon};
use crate::panels::result_table::ResultTable;
use crate::runtime;
use crate::session::{MongoTabMode, SavedTab};
use crate::shortcuts;
use crate::state::{ProfilesModel, StatusMessage};
use crate::syntax::highlight_text;

gpui_kit::actions!(kestrel_mongo, [RunMongoQuery, StopMongoQuery]);

/// Height of the crisp top identity row.
const HEADER_HEIGHT: Pixels = px(40.);

/// Deadline for one find/aggregate request.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Page size presets offered by the footer selector.
const PAGE_SIZE_PRESETS: [u32; 4] = [25, 50, 100, 200];

/// Default page size.
const DEFAULT_PAGE_SIZE: u32 = 50;

/// Warning shown in the production confirmation for document deletion.
pub(crate) const DELETE_WARNING: &str =
    "Deleting a document permanently removes it from the collection and cannot be undone.";

/// Warning shown for aggregation pipelines containing `$out` or `$merge`.
pub(crate) const WRITE_PIPELINE_WARNING: &str =
    "Aggregation write stages ($out / $merge) modify data on the server and cannot be undone.";

/// Notice shown after stopping a read query.
pub(crate) const STOPPED_NOTICE: &str = "Stopped waiting";

/// Notice shown after stopping a write aggregation (the server may finish it anyway).
pub(crate) const STOPPED_WRITE_NOTICE: &str =
    "Stopped waiting — the server may still complete this write";

/// Events raised by [`MongoPanel`] so the workspace can drop its tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MongoPanelEvent {
    /// The panel left the dock; the tab for this connection can be forgotten.
    Closed(Uuid),
    /// Persisted editor state changed and should be saved.
    SessionChanged,
}

/// Table/JSON presentation of the current result page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResultView {
    Table,
    Json,
}

/// What the inline document editor will write on save.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorMode {
    New,
    Edit { id_ejson: String },
}

/// Inline JSON editor drawer state.
struct DocumentEditor {
    mode: EditorMode,
    editor: Entity<TextareaState>,
    loading: bool,
    valid: bool,
    error: Option<String>,
    _subscription: Subscription,
}

/// Stable identity of a connection endpoint captured before a write confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MongoEndpointIdentity {
    kind: ServiceKind,
    host: String,
    port: Option<u16>,
    auth: AuthMethod,
    database: Option<String>,
    auth_source: Option<String>,
    tls: TlsMode,
    environment: Environment,
    read_only: bool,
}

/// Captured target of a MongoDB write, so confirming can never write to a changed connection,
/// collection or panel state than the user reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MongoWriteTarget {
    endpoint: MongoEndpointIdentity,
    database: String,
    collection: String,
    generation: u64,
}

/// Payload of a document editor save.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorWritePayload {
    Insert(String),
    Replace { id_ejson: String, doc_json: String },
}

/// A dockable MongoDB collection browser bound to one connection profile.
pub struct MongoPanel {
    profile: ConnectionProfile,
    read_only: bool,
    missing: bool,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    focus_handle: FocusHandle,

    database: Option<String>,
    collection: Option<String>,
    collection_type: CollectionType,

    mode: MongoTabMode,
    result_view: ResultView,

    filter_input: Entity<InputState>,
    sort_input: Entity<InputState>,
    projection_input: Entity<InputState>,
    pipeline_editor: Entity<TextareaState>,
    page_size_select: Entity<SelectState<Vec<SharedString>>>,

    documents: Vec<DocumentRow>,
    table: ResultTable,
    page: u64,
    page_size: u32,
    has_more: bool,
    total: Option<u64>,
    total_is_estimate: bool,
    elapsed_ms: u64,
    result_loaded: bool,
    result_mode: Option<MongoTabMode>,

    editor: Option<DocumentEditor>,
    editor_load_task: Option<Task<()>>,
    editor_load_seq: u64,

    status: Option<StatusMessage>,

    running: bool,
    running_write_pipeline: bool,
    run_cancel: Option<CancellationToken>,
    run_task: Option<Task<()>>,
    run_seq: u64,

    mutating: bool,
    mutation_task: Option<Task<()>>,

    generation: u64,
    needs_connect: bool,
    _subscriptions: Vec<Subscription>,
}

impl MongoPanel {
    /// Builds the panel state and leases the connection without touching the network.
    #[allow(clippy::too_many_arguments)]
    fn build(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        database: Option<String>,
        collection: Option<String>,
        collection_type: CollectionType,
        mode: MongoTabMode,
        filter: String,
        sort: String,
        projection: String,
        pipeline: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let read_only = profile.read_only;
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("{}")
                .default_value(filter)
                .clean_on_escape()
        });
        let sort_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("{ \"_id\": -1 }")
                .default_value(sort)
                .clean_on_escape()
        });
        let projection_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("{}")
                .default_value(projection)
                .clean_on_escape()
        });
        let pipeline_editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("[ { \"$match\": {} } ]")
                .default_value(pipeline)
                .auto_grow(4, 14)
        });
        let page_size_items: Vec<SharedString> = PAGE_SIZE_PRESETS
            .iter()
            .map(|size| SharedString::from(size.to_string()))
            .collect();
        let page_size_select =
            cx.new(|cx| SelectState::new(page_size_items, Some(IndexPath::new(1)), window, cx));

        let table = ResultTable::new(Arc::new(TabularResult::empty()), window, cx);
        table.set_read_only(true, cx);

        let mut this = Self {
            read_only,
            profile,
            missing: false,
            profiles,
            connections: connections.clone(),
            focus_handle: cx.focus_handle(),
            database,
            collection,
            collection_type,
            mode,
            result_view: ResultView::Table,
            filter_input,
            sort_input,
            projection_input,
            pipeline_editor,
            page_size_select,
            documents: Vec::new(),
            table,
            page: 0,
            page_size: DEFAULT_PAGE_SIZE,
            has_more: false,
            total: None,
            total_is_estimate: false,
            elapsed_ms: 0,
            result_loaded: false,
            result_mode: None,
            editor: None,
            editor_load_task: None,
            editor_load_seq: 0,
            status: None,
            running: false,
            running_write_pipeline: false,
            run_cancel: None,
            run_task: None,
            run_seq: 0,
            mutating: false,
            mutation_task: None,
            generation: 0,
            needs_connect: false,
            _subscriptions: Vec::new(),
        };
        this.subscribe(window, cx);
        let id = this.profile.id;
        connections.update(cx, |manager, _| manager.add_lease(id));
        this
    }

    /// Builds a landing panel for a MongoDB connection and opens the shared session.
    pub fn new(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(
            profile,
            profiles,
            connections,
            None,
            None,
            CollectionType::Collection,
            MongoTabMode::Find,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            window,
            cx,
        );
        this.connect(window, cx);
        this
    }

    /// Builds a collection panel and opens the shared session.
    #[allow(clippy::too_many_arguments)]
    pub fn for_collection(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        database: String,
        collection: String,
        collection_type: CollectionType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(
            profile,
            profiles,
            connections,
            Some(database),
            Some(collection),
            collection_type,
            MongoTabMode::Find,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            window,
            cx,
        );
        this.connect(window, cx);
        this
    }

    /// Builds a lazily restorable panel; the first activation connects it without auto-running.
    #[allow(clippy::too_many_arguments)]
    pub fn restored(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        database: Option<String>,
        collection: Option<String>,
        view: bool,
        mode: MongoTabMode,
        filter: String,
        sort: String,
        projection: String,
        pipeline: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let collection_type = if view {
            CollectionType::View
        } else {
            CollectionType::Collection
        };
        let mut this = Self::build(
            profile,
            profiles,
            connections,
            database,
            collection,
            collection_type,
            mode,
            filter,
            sort,
            projection,
            pipeline,
            window,
            cx,
        );
        this.needs_connect = true;
        this
    }

    /// Opens the shared session without running any query.
    fn connect(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, cx| manager.ensure_connected(id, cx));
        cx.notify();
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for input in [&self.filter_input, &self.sort_input, &self.projection_input] {
            let input = input.clone();
            self._subscriptions.push(cx.subscribe_in(
                &input,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        cx.emit(MongoPanelEvent::SessionChanged);
                    }
                    InputEvent::PressEnter {
                        secondary: true, ..
                    } => {
                        this.run_query(window, cx);
                    }
                    _ => {}
                },
            ));
        }

        let pipeline = self.pipeline_editor.clone();
        self._subscriptions.push(cx.subscribe_in(
            &pipeline,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    cx.emit(MongoPanelEvent::SessionChanged);
                }
                InputEvent::PressEnter {
                    secondary: true, ..
                } => {
                    this.run_query(window, cx);
                }
                _ => {}
            },
        ));

        let select = self.page_size_select.clone();
        self._subscriptions.push(cx.subscribe_in(
            &select,
            window,
            |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(Some(label)) = event else {
                    return;
                };
                let Ok(size) = label.trim().parse::<u32>() else {
                    return;
                };
                this.set_page_size(size, window, cx);
            },
        ));

        let connections = self.connections.clone();
        self._subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, _window, cx| {
                let ConnectionEvent::StateChanged(id) = event else {
                    return;
                };
                if *id != this.profile.id {
                    return;
                }
                cx.notify();
            },
        ));

        let table_state = self.table.state().clone();
        self._subscriptions
            .push(cx.observe(&table_state, |_, _, cx| cx.notify()));
        self._subscriptions.push(cx.subscribe_in(
            &table_state,
            window,
            |_, _, _: &TableEvent, _, _| {},
        ));
    }

    /// Persisted session description of this panel.
    pub fn saved_tab(&self, cx: &App) -> SavedTab {
        SavedTab::Document {
            connection_id: self.profile.id,
            database: self.database.clone(),
            collection: self.collection.clone(),
            view: self.is_view(),
            mode: self.mode,
            filter: self.filter_input.read(cx).value().to_string(),
            sort: self.sort_input.read(cx).value().to_string(),
            projection: self.projection_input.read(cx).value().to_string(),
            pipeline: self.pipeline_editor.read(cx).value().to_string(),
        }
    }

    /// The profile this panel is bound to.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Database shown by this tab, when any.
    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// Collection shown by this tab, when any.
    pub fn collection(&self) -> Option<&str> {
        self.collection.as_deref()
    }

    /// Collection kind captured from the explorer.
    pub fn collection_type(&self) -> &CollectionType {
        &self.collection_type
    }

    /// Active query mode.
    pub fn mode(&self) -> MongoTabMode {
        self.mode
    }

    /// Focus context for the AI Copilot.
    pub fn agent_focus(&self) -> AgentFocus {
        AgentFocus::Document {
            connection: self.profile.id,
            database: self.database.clone(),
            collection: self.collection.clone(),
        }
    }

    /// Replaces the profile snapshot after an edit and invalidates pending confirmations.
    ///
    /// When the endpoint changes, results and the inline editor from the previous server are
    /// discarded and any in-flight tasks are cancelled so stale data cannot leak across
    /// connections.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        let endpoint_changed = endpoint_identity_for(&profile) != self.endpoint_identity();
        self.read_only = profile.read_only;
        self.profile = profile;
        self.missing = false;
        if endpoint_changed {
            self.stop_tasks(cx);
            self.documents.clear();
            self.table.set_result(Arc::new(TabularResult::empty()), cx);
            self.table.clear_selection(cx);
            self.result_loaded = false;
            self.result_mode = None;
            self.has_more = false;
            self.total = None;
            self.total_is_estimate = false;
            self.elapsed_ms = 0;
            self.page = 0;
            self.editor = None;
            self.status = None;
        } else {
            self.generation = self.generation.wrapping_add(1);
        }
        cx.notify();
    }

    /// Changes the page size and restarts the loaded query from the first page.
    fn set_page_size(&mut self, size: u32, window: &mut Window, cx: &mut Context<Self>) {
        if !PAGE_SIZE_PRESETS.contains(&size) || self.page_size == size {
            return;
        }
        self.page_size = size;
        self.page = 0;
        let can_rerun = self.result_loaded
            && !self.missing
            && !self.running
            && !self.mutating
            && self.session_status(cx) == ConnectionStatus::Ready
            && !window.has_active_dialog(cx);
        if can_rerun {
            self.refresh_current_page(window, cx);
        }
        self.has_more = false;
        cx.notify();
    }

    /// Marks the panel as pointing at a profile that no longer exists.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.missing = true;
        self.stop_tasks(cx);
        self.documents.clear();
        self.table.set_result(Arc::new(TabularResult::empty()), cx);
        self.result_loaded = false;
        self.result_mode = None;
        self.editor = None;
        self.status = None;
        cx.notify();
    }

    fn stop_tasks(&mut self, _cx: &mut App) {
        if let Some(token) = self.run_cancel.take() {
            token.cancel();
        }
        self.run_task = None;
        self.mutation_task = None;
        self.editor_load_task = None;
        self.running = false;
        self.running_write_pipeline = false;
        self.mutating = false;
        self.run_seq = self.run_seq.wrapping_add(1);
        self.editor_load_seq = self.editor_load_seq.wrapping_add(1);
        self.generation = self.generation.wrapping_add(1);
    }

    fn session_status(&self, cx: &App) -> ConnectionStatus {
        self.connections.read(cx).status(self.profile.id)
    }

    fn is_view(&self) -> bool {
        matches!(self.collection_type, CollectionType::View)
    }

    fn effective_read_only(&self) -> bool {
        self.read_only || self.profile.read_only
    }

    fn endpoint_identity(&self) -> MongoEndpointIdentity {
        endpoint_identity_for(&self.profile)
    }

    fn selected_row(&self, cx: &App) -> Option<usize> {
        self.table
            .selected_row(cx)
            .filter(|row| *row < self.documents.len())
    }

    fn selected_document_id(&self, cx: &App) -> Option<String> {
        let row = self.selected_row(cx)?;
        self.documents.get(row)?.id.clone()
    }

    fn aggregate_results_visible(&self) -> bool {
        self.result_mode == Some(MongoTabMode::Aggregate)
    }

    fn can_new_document(&self) -> bool {
        !self.missing
            && !self.effective_read_only()
            && self.database.is_some()
            && self.collection.is_some()
            && !self.is_view()
    }

    fn can_edit_document(&self, cx: &App) -> bool {
        !self.missing
            && !self.effective_read_only()
            && !self.is_view()
            && !self.aggregate_results_visible()
            && self.selected_document_id(cx).is_some()
    }

    fn can_delete_document(&self, cx: &App) -> bool {
        self.can_edit_document(cx)
    }

    fn report(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.profiles.update(cx, |model, cx| {
            model.set_status(message.clone(), cx);
        });
        self.status = Some(message);
        cx.notify();
    }

    fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.report(StatusMessage::error(message), cx);
    }

    fn set_mode(&mut self, mode: MongoTabMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        cx.emit(MongoPanelEvent::SessionChanged);
        cx.notify();
    }

    fn set_result_view(&mut self, view: ResultView, cx: &mut Context<Self>) {
        if self.result_view == view {
            return;
        }
        self.result_view = view;
        cx.notify();
    }

    fn cancel_running(&mut self, cx: &mut Context<Self>) {
        if !self.running {
            return;
        }
        let message = if self.running_write_pipeline {
            STOPPED_WRITE_NOTICE
        } else {
            STOPPED_NOTICE
        };
        if let Some(token) = self.run_cancel.take() {
            token.cancel();
        }
        self.run_task = None;
        self.run_seq = self.run_seq.wrapping_add(1);
        self.running = false;
        self.running_write_pipeline = false;
        self.generation = self.generation.wrapping_add(1);
        self.status = Some(StatusMessage::success(message));
        cx.notify();
    }

    fn validate_find_inputs(&self, cx: &App) -> Result<(), String> {
        for (label, input) in [
            ("Filter", &self.filter_input),
            ("Sort", &self.sort_input),
            ("Projection", &self.projection_input),
        ] {
            let text = input.read(cx).value().to_string();
            if text.trim().is_empty() {
                continue;
            }
            validate_document_json(&text).map_err(|error| format!("{label}: {error}"))?;
        }
        Ok(())
    }

    /// Runs the current mode's query from the first page.
    fn run_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_query_at_page(0, window, cx);
    }

    fn run_query_at_page(&mut self, page: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.missing || self.running || self.mutating || window.has_active_dialog(cx) {
            return;
        }
        let Some(database) = self.database.clone() else {
            return;
        };
        let Some(collection) = self.collection.clone() else {
            return;
        };
        if self.session_status(cx) != ConnectionStatus::Ready {
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            self.set_error("Not connected".to_string(), cx);
            return;
        }

        match self.mode {
            MongoTabMode::Find => {
                if let Err(message) = self.validate_find_inputs(cx) {
                    self.set_error(message, cx);
                    return;
                }
                let filter = self.filter_input.read(cx).value().to_string();
                let sort = self.sort_input.read(cx).value().to_string();
                let projection = self.projection_input.read(cx).value().to_string();
                self.start_find(
                    database, collection, filter, sort, projection, page, window, cx,
                );
            }
            MongoTabMode::Aggregate => {
                let pipeline = self.pipeline_editor.read(cx).value().to_string();
                let is_write = match pipeline_is_write(&pipeline) {
                    Ok(is_write) => is_write,
                    Err(error) => {
                        self.set_error(format!("Invalid aggregation pipeline: {error}"), cx);
                        return;
                    }
                };
                if is_write && self.effective_read_only() {
                    self.set_error(
                        "Connection is read-only — write pipelines are blocked".to_string(),
                        cx,
                    );
                    return;
                }
                if !is_write {
                    self.start_aggregate(database, collection, pipeline, page, window, cx);
                    return;
                }

                let target = self.write_target(database, collection);
                let preview = aggregate_preview(
                    target.database.as_str(),
                    target.collection.as_str(),
                    &pipeline,
                );
                if self.profile.environment == Environment::Prod {
                    let panel = cx.entity().downgrade();
                    let connection_name = self.profile.name.clone();
                    let database = Some(target.database.clone());
                    let target_for_confirm = target.clone();
                    let pipeline_for_confirm = pipeline.clone();
                    crate::dialogs::open_prod_write_confirm_dialog(
                        connection_name,
                        database,
                        preview,
                        Some("json"),
                        Some(WRITE_PIPELINE_WARNING.to_string()),
                        move |window, cx| {
                            let target = target_for_confirm.clone();
                            let pipeline = pipeline_for_confirm.clone();
                            let _ = panel.update(cx, |this, cx| {
                                this.confirm_write_pipeline(target, pipeline, page, window, cx);
                            });
                        },
                        window,
                        cx,
                    );
                } else {
                    let panel = cx.entity().downgrade();
                    let description = format!(
                        "Run a $out/$merge pipeline against `{}.{}`? {WRITE_PIPELINE_WARNING}",
                        target.database, target.collection
                    );
                    let target_for_confirm = target.clone();
                    let pipeline_for_confirm = pipeline.clone();
                    window.open_alert_dialog(cx, move |alert, _window, _cx| {
                        let panel = panel.clone();
                        let target = target_for_confirm.clone();
                        let pipeline = pipeline_for_confirm.clone();
                        alert
                            .confirm()
                            .title("Run write pipeline")
                            .description(description.clone())
                            .ok_text("Run Pipeline")
                            .ok_variant(ButtonVariant::Danger)
                            .on_ok(move |_, window, cx| {
                                let target = target.clone();
                                let pipeline = pipeline.clone();
                                let _ = panel.update(cx, |this, cx| {
                                    this.confirm_write_pipeline(target, pipeline, page, window, cx);
                                });
                                true
                            })
                    });
                }
                cx.notify();
            }
        }
    }

    fn write_target(&self, database: String, collection: String) -> MongoWriteTarget {
        MongoWriteTarget {
            endpoint: self.endpoint_identity(),
            database,
            collection,
            generation: self.generation,
        }
    }

    fn validate_write_target(&mut self, target: &MongoWriteTarget, cx: &mut Context<Self>) -> bool {
        if self.effective_read_only() {
            self.set_error("Connection is read-only — write cancelled".to_string(), cx);
            return false;
        }
        let live_profile = self.profiles.read(cx).profile(self.profile.id).cloned();
        if live_profile
            .as_ref()
            .is_some_and(|profile| endpoint_identity_for(profile) != target.endpoint)
        {
            self.set_error("Connection changed — write cancelled".to_string(), cx);
            return false;
        }
        if self.endpoint_identity() != target.endpoint {
            self.set_error("Connection changed — write cancelled".to_string(), cx);
            return false;
        }
        if self.database.as_deref() != Some(target.database.as_str())
            || self.collection.as_deref() != Some(target.collection.as_str())
        {
            self.set_error("Collection changed — write cancelled".to_string(), cx);
            return false;
        }
        if self.generation != target.generation {
            self.set_error("Connection state changed — write cancelled".to_string(), cx);
            return false;
        }
        true
    }

    fn apply_page(&mut self, page: DocumentPage, mode: MongoTabMode, cx: &mut Context<Self>) {
        self.documents = page.documents;
        let result = tabular_result_from_documents(&self.documents);
        self.table.set_result(Arc::new(result), cx);
        self.table.set_read_only(true, cx);
        self.has_more = page.has_more;
        self.total = page.total;
        self.total_is_estimate = page.total_is_estimate;
        self.elapsed_ms = page.elapsed_ms;
        self.result_loaded = true;
        self.result_mode = Some(mode);
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn start_find(
        &mut self,
        database: String,
        collection: String,
        filter: String,
        sort: String,
        projection: String,
        page: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(provider) = self.connections.read(cx).documents(self.profile.id) else {
            self.set_error("Not connected".to_string(), cx);
            return;
        };
        let cancel = CancellationToken::new();
        self.run_cancel = Some(cancel.clone());
        let request = DocumentFindRequest {
            database,
            collection,
            filter: (!filter.trim().is_empty()).then_some(filter),
            sort: (!sort.trim().is_empty()).then_some(sort),
            projection: (!projection.trim().is_empty()).then_some(projection),
            limit: self.page_size,
            skip: page.saturating_mul(u64::from(self.page_size)),
            timeout: QUERY_TIMEOUT,
            cancel: Some(cancel),
            read_only: self.effective_read_only(),
        };
        self.page = page;
        self.running = true;
        self.running_write_pipeline = false;
        self.run_seq = self.run_seq.wrapping_add(1);
        let seq = self.run_seq;
        self.status = None;
        cx.notify();

        let task = runtime::spawn_io(cx, async move { provider.find_documents(request).await });
        self.run_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.run_seq != seq {
                    return;
                }
                this.running = false;
                this.run_cancel = None;
                this.running_write_pipeline = false;
                match result {
                    Ok(page) => this.apply_page(page, MongoTabMode::Find, cx),
                    Err(CoreError::Cancelled) => {
                        this.status = Some(StatusMessage::success(STOPPED_NOTICE));
                    }
                    Err(error) => this.set_error(format!("Query failed: {error}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn start_aggregate(
        &mut self,
        database: String,
        collection: String,
        pipeline: String,
        page: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(provider) = self.connections.read(cx).documents(self.profile.id) else {
            self.set_error("Not connected".to_string(), cx);
            return;
        };
        let is_write = match pipeline_is_write(&pipeline) {
            Ok(is_write) => is_write,
            Err(error) => {
                self.set_error(format!("Invalid aggregation pipeline: {error}"), cx);
                return;
            }
        };
        let cancel = CancellationToken::new();
        self.run_cancel = Some(cancel.clone());
        let request = DocumentAggregateRequest {
            database,
            collection,
            pipeline,
            limit: self.page_size,
            skip: page.saturating_mul(u64::from(self.page_size)),
            timeout: QUERY_TIMEOUT,
            cancel: Some(cancel),
            read_only: self.effective_read_only(),
        };
        self.page = page;
        self.running = true;
        self.running_write_pipeline = is_write;
        self.run_seq = self.run_seq.wrapping_add(1);
        let seq = self.run_seq;
        self.status = None;
        cx.notify();

        let task = runtime::spawn_io(cx, async move { provider.aggregate(request).await });
        self.run_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.run_seq != seq {
                    return;
                }
                this.running = false;
                this.run_cancel = None;
                let was_write = this.running_write_pipeline;
                this.running_write_pipeline = false;
                match result {
                    Ok(page) => {
                        this.apply_page(page, MongoTabMode::Aggregate, cx);
                        if was_write {
                            this.status = Some(StatusMessage::success("Pipeline completed"));
                        }
                    }
                    Err(CoreError::Cancelled) => {
                        this.status = Some(StatusMessage::success(if was_write {
                            STOPPED_WRITE_NOTICE
                        } else {
                            STOPPED_NOTICE
                        }));
                    }
                    Err(error) => this.set_error(format!("Aggregation failed: {error}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn confirm_write_pipeline(
        &mut self,
        target: MongoWriteTarget,
        pipeline: String,
        page: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.validate_write_target(&target, cx) {
            return;
        }
        if !matches!(pipeline_is_write(&pipeline), Ok(true)) {
            self.set_error(
                "Aggregation pipeline is not a write pipeline".to_string(),
                cx,
            );
            return;
        }
        self.start_aggregate(
            target.database.clone(),
            target.collection.clone(),
            pipeline,
            page,
            window,
            cx,
        );
    }

    fn refresh_current_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.missing || self.session_status(cx) != ConnectionStatus::Ready {
            return;
        }
        let Some(database) = self.database.clone() else {
            return;
        };
        let Some(collection) = self.collection.clone() else {
            return;
        };
        match self.mode {
            MongoTabMode::Find => {
                if self.validate_find_inputs(cx).is_err() {
                    return;
                }
                let filter = self.filter_input.read(cx).value().to_string();
                let sort = self.sort_input.read(cx).value().to_string();
                let projection = self.projection_input.read(cx).value().to_string();
                let page = self.page;
                self.start_find(
                    database, collection, filter, sort, projection, page, window, cx,
                );
            }
            MongoTabMode::Aggregate => {
                let pipeline = self.pipeline_editor.read(cx).value().to_string();
                if matches!(pipeline_is_write(&pipeline), Ok(false)) {
                    let page = self.page;
                    self.start_aggregate(database, collection, pipeline, page, window, cx);
                }
            }
        }
    }

    fn close_editor(&mut self, cx: &mut Context<Self>) {
        self.editor_load_seq = self.editor_load_seq.wrapping_add(1);
        self.editor = None;
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn make_editor_state(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
        mode: EditorMode,
        value: &str,
        placeholder: &'static str,
        loading: bool,
        valid: bool,
        error: Option<String>,
    ) -> DocumentEditor {
        let editor = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(placeholder)
                .default_value(value)
                .auto_grow(6, 20)
        });
        let subscription = cx.subscribe_in(
            &editor,
            window,
            |this, _, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_editor_validation(cx);
                }
            },
        );
        DocumentEditor {
            mode,
            editor,
            loading,
            valid,
            error,
            _subscription: subscription,
        }
    }

    fn open_new_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_new_document() || self.mutating || self.missing {
            return;
        }
        if self.effective_read_only() {
            self.set_error(
                "Connection is read-only — writes are blocked".to_string(),
                cx,
            );
            return;
        }
        self.editor_load_seq = self.editor_load_seq.wrapping_add(1);
        let editor = self.make_editor_state(
            window,
            cx,
            EditorMode::New,
            "{}",
            "{\n  \"_id\": ...\n}",
            false,
            true,
            None,
        );
        self.editor = Some(editor);
        cx.notify();
    }

    fn open_edit_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_edit_document(cx) || self.mutating || self.running || self.missing {
            return;
        }
        if self.effective_read_only() {
            self.set_error(
                "Connection is read-only — writes are blocked".to_string(),
                cx,
            );
            return;
        }
        let Some(id_ejson) = self.selected_document_id(cx) else {
            return;
        };
        let Some(database) = self.database.clone() else {
            return;
        };
        let Some(collection) = self.collection.clone() else {
            return;
        };
        let Some(provider) = self.connections.read(cx).documents(self.profile.id) else {
            self.set_error("Not connected".to_string(), cx);
            return;
        };
        let filter = id_filter_json(&id_ejson).to_string();
        self.editor_load_seq = self.editor_load_seq.wrapping_add(1);
        let seq = self.editor_load_seq;
        let editor = self.make_editor_state(
            window,
            cx,
            EditorMode::Edit {
                id_ejson: id_ejson.clone(),
            },
            "",
            "Loading document…",
            true,
            false,
            None,
        );
        self.editor = Some(editor);
        cx.notify();

        let request = DocumentFindRequest {
            database,
            collection,
            filter: Some(filter),
            sort: None,
            projection: None,
            limit: 1,
            skip: 0,
            timeout: QUERY_TIMEOUT,
            cancel: None,
            read_only: self.effective_read_only(),
        };
        let task = runtime::spawn_io(cx, async move { provider.find_documents(request).await });
        self.editor_load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.editor_load_seq != seq {
                    return;
                }
                let Some(editor) = this.editor.as_mut() else {
                    return;
                };
                editor.loading = false;
                match result {
                    Ok(page) => {
                        if let Some(row) = page.documents.first() {
                            let canonical = row.canonical.clone();
                            editor.loading = false;
                            editor.editor.update(cx, |state, cx| {
                                state.set_value(canonical, window, cx);
                            });
                            let text = editor.editor.read(cx).value().to_string();
                            match validate_document_json(&text) {
                                Ok(()) => {
                                    editor.valid = true;
                                    editor.error = None;
                                }
                                Err(error) => {
                                    editor.valid = false;
                                    editor.error = Some(error);
                                }
                            }
                        } else {
                            editor.valid = false;
                            editor.error = Some("The document no longer exists.".to_string());
                        }
                    }
                    Err(error) => {
                        editor.valid = false;
                        editor.error = Some(format!("Could not load document: {error}"));
                    }
                }
                cx.notify();
            });
        }));
    }

    fn refresh_editor_validation(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        if editor.loading {
            return;
        }
        let text = editor.editor.read(cx).value().to_string();
        match validate_document_json(&text) {
            Ok(()) => {
                editor.valid = true;
                editor.error = None;
            }
            Err(error) => {
                editor.valid = false;
                editor.error = Some(error);
            }
        }
        cx.notify();
    }

    fn save_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mutating || self.running {
            return;
        }
        if self.effective_read_only() {
            self.set_error(
                "Connection is read-only — writes are blocked".to_string(),
                cx,
            );
            return;
        }
        let Some(database) = self.database.clone() else {
            return;
        };
        let Some(collection) = self.collection.clone() else {
            return;
        };
        if self.is_view() {
            self.set_error("This collection is a read-only view".to_string(), cx);
            return;
        }
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        if editor.loading {
            return;
        }
        let mode = editor.mode.clone();
        let doc_json = editor.editor.read(cx).value().to_string();
        if let Err(error) = validate_document_json(&doc_json) {
            if let Some(editor) = self.editor.as_mut() {
                editor.valid = false;
                editor.error = Some(error);
            }
            cx.notify();
            return;
        }

        let target = self.write_target(database.clone(), collection.clone());
        let (payload, preview) = match &mode {
            EditorMode::New => (
                EditorWritePayload::Insert(doc_json.clone()),
                insert_preview(&database, &collection, &doc_json),
            ),
            EditorMode::Edit { id_ejson } => (
                EditorWritePayload::Replace {
                    id_ejson: id_ejson.clone(),
                    doc_json: doc_json.clone(),
                },
                replace_preview(&database, &collection, id_ejson, &doc_json),
            ),
        };

        if self.profile.environment == Environment::Prod {
            let panel = cx.entity().downgrade();
            let connection_name = self.profile.name.clone();
            let target_for_confirm = target.clone();
            let payload_for_confirm = payload.clone();
            let mode_for_confirm = mode.clone();
            crate::dialogs::open_prod_write_confirm_dialog(
                connection_name,
                Some(database),
                preview,
                Some("json"),
                None,
                move |window, cx| {
                    let target = target_for_confirm.clone();
                    let payload = payload_for_confirm.clone();
                    let mode = mode_for_confirm.clone();
                    let _ = panel.update(cx, |this, cx| {
                        this.confirm_editor_write(target, payload, mode, window, cx);
                    });
                },
                window,
                cx,
            );
            cx.notify();
            return;
        }
        self.confirm_editor_write(target, payload, mode, window, cx);
    }

    fn confirm_editor_write(
        &mut self,
        target: MongoWriteTarget,
        payload: EditorWritePayload,
        mode: EditorMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.validate_write_target(&target, cx) {
            return;
        }
        self.start_editor_write(target, payload, mode, window, cx);
    }

    fn start_editor_write(
        &mut self,
        target: MongoWriteTarget,
        payload: EditorWritePayload,
        mode: EditorMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mutating {
            return;
        }
        let Some(provider) = self.connections.read(cx).documents(self.profile.id) else {
            self.set_error("Not connected".to_string(), cx);
            return;
        };
        self.mutating = true;
        self.status = None;
        cx.notify();
        let database = target.database.clone();
        let collection = target.collection.clone();
        let task = runtime::spawn_io(cx, async move {
            match payload {
                EditorWritePayload::Insert(doc_json) => provider
                    .insert_document(&database, &collection, &doc_json)
                    .await
                    .map(|_| ()),
                EditorWritePayload::Replace { id_ejson, doc_json } => {
                    provider
                        .replace_document(&database, &collection, &id_ejson, &doc_json)
                        .await
                }
            }
        });
        self.mutation_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.mutating = false;
                match result {
                    Ok(()) => {
                        this.editor = None;
                        this.refresh_current_page(window, cx);
                        let message = match mode {
                            EditorMode::New => "Document inserted",
                            EditorMode::Edit { .. } => "Document replaced",
                        };
                        this.report(StatusMessage::success(message), cx);
                    }
                    Err(error) => {
                        let message = format!("Could not save document: {error}");
                        if let Some(editor) = this.editor.as_mut() {
                            editor.error = Some(message.clone());
                            editor.valid = false;
                        }
                        this.set_error(message, cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mutating || self.running {
            return;
        }
        if self.effective_read_only() {
            self.set_error("Connection is read-only — delete blocked".to_string(), cx);
            return;
        }
        if !self.can_delete_document(cx) {
            return;
        }
        let Some(id_ejson) = self.selected_document_id(cx) else {
            return;
        };
        let Some(database) = self.database.clone() else {
            return;
        };
        let Some(collection) = self.collection.clone() else {
            return;
        };
        let target = self.write_target(database.clone(), collection.clone());
        if self.profile.environment == Environment::Prod {
            let panel = cx.entity().downgrade();
            let connection_name = self.profile.name.clone();
            let preview = delete_preview(&database, &collection, &id_ejson);
            let target_for_confirm = target.clone();
            let id_for_confirm = id_ejson.clone();
            crate::dialogs::open_prod_write_confirm_dialog(
                connection_name,
                Some(database),
                preview,
                Some("json"),
                Some(DELETE_WARNING.to_string()),
                move |window, cx| {
                    let target = target_for_confirm.clone();
                    let id = id_for_confirm.clone();
                    let _ = panel.update(cx, |this, cx| {
                        this.confirm_delete(target, id, window, cx);
                    });
                },
                window,
                cx,
            );
            cx.notify();
        } else {
            let panel = cx.entity().downgrade();
            let description = format!(
                "Permanently delete `_id` {id_ejson} from `{database}.{collection}`? This cannot be undone."
            );
            let target_for_confirm = target.clone();
            let id_for_confirm = id_ejson.clone();
            window.open_alert_dialog(cx, move |alert, _window, _cx| {
                let panel = panel.clone();
                let target = target_for_confirm.clone();
                let id = id_for_confirm.clone();
                alert
                    .confirm()
                    .title("Delete document")
                    .description(description.clone())
                    .ok_text("Delete")
                    .ok_variant(ButtonVariant::Danger)
                    .on_ok(move |_, window, cx| {
                        let target = target.clone();
                        let id = id.clone();
                        let _ = panel.update(cx, |this, cx| {
                            this.confirm_delete(target, id, window, cx);
                        });
                        true
                    })
            });
            cx.notify();
        }
    }

    fn confirm_delete(
        &mut self,
        target: MongoWriteTarget,
        id_ejson: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.validate_write_target(&target, cx) {
            return;
        }
        self.start_delete(target, id_ejson, window, cx);
    }

    fn start_delete(
        &mut self,
        target: MongoWriteTarget,
        id_ejson: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.mutating {
            return;
        }
        let Some(provider) = self.connections.read(cx).documents(self.profile.id) else {
            self.set_error("Not connected".to_string(), cx);
            return;
        };
        self.mutating = true;
        self.status = None;
        cx.notify();
        let database = target.database.clone();
        let collection = target.collection.clone();
        let task = runtime::spawn_io(cx, async move {
            provider
                .delete_document(&database, &collection, &id_ejson)
                .await
        });
        self.mutation_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.mutating = false;
                match result {
                    Ok(removed) => {
                        this.refresh_current_page(window, cx);
                        let message = if removed {
                            "Document deleted"
                        } else {
                            "No document matched the delete filter"
                        };
                        this.report(StatusMessage::success(message), cx);
                    }
                    Err(error) => {
                        this.set_error(format!("Could not delete document: {error}"), cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn copy_json(&mut self, cx: &mut Context<Self>) {
        let selected = self.selected_row(cx);
        let text = match selected {
            Some(index) => self
                .documents
                .get(index)
                .map(|doc| pretty_relaxed_json(&doc.relaxed))
                .unwrap_or_default(),
            None => self
                .documents
                .iter()
                .map(|doc| pretty_relaxed_json(&doc.relaxed))
                .collect::<Vec<_>>()
                .join("\n\n"),
        };
        if text.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.report(StatusMessage::success("Copied JSON"), cx);
    }

    fn tab_button(&self, mode: MongoTabMode, cx: &mut Context<Self>) -> Button {
        let (id, label) = match mode {
            MongoTabMode::Find => ("mongo-mode-find", "Find"),
            MongoTabMode::Aggregate => ("mongo-mode-aggregate", "Aggregate"),
        };
        let selected = self.mode == mode;
        Button::new(id)
            .debug_selector(move || id.to_string())
            .small()
            .label(label)
            .when(selected, |this| this.primary())
            .when(!selected, |this| this.ghost())
            .on_click(cx.listener(move |this, _, _, cx| this.set_mode(mode, cx)))
    }

    fn view_button(
        &self,
        view: ResultView,
        label: &'static str,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> Button {
        let selected = self.result_view == view;
        Button::new(id)
            .debug_selector(move || id.to_string())
            .small()
            .label(label)
            .when(selected, |this| this.primary())
            .when(!selected, |this| this.ghost())
            .on_click(cx.listener(move |this, _, _, cx| this.set_result_view(view, cx)))
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let connected = self.session_status(cx) == ConnectionStatus::Ready;
        let toolbar_bg = self
            .profile
            .color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.5));
        let has_collection = self.database.is_some() && self.collection.is_some();
        let can_run =
            connected && has_collection && !self.running && !self.mutating && !self.missing;
        let can_edit = self.can_edit_document(cx) && !self.running && !self.mutating;
        let can_delete = self.can_delete_document(cx) && !self.running && !self.mutating;
        let can_new = self.can_new_document() && !self.running && !self.mutating;

        let header = h_flex()
            .id("mongo-header")
            .debug_selector(|| "mongo-header".to_string())
            .h(HEADER_HEIGHT)
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px_2()
            .gap_2()
            .items_center()
            .bg(toolbar_bg)
            .border_b_1()
            .border_color(theme.border)
            .child(service_brand_icon(ServiceKind::MongoDb, px(16.)))
            .child(
                div()
                    .flex_shrink_0()
                    .text_sm()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(self.profile.name.clone()),
            )
            .when_some(self.database.clone(), |this, database| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("›"),
                )
                .child(div().text_xs().text_color(theme.foreground).child(database))
            })
            .when_some(self.collection.clone(), |this, collection| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("›"),
                )
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.foreground)
                        .child(collection),
                )
            })
            .child(div().flex_1().min_w_0())
            .when(self.is_view(), |this| {
                this.child(Tag::secondary().small().child("VIEW"))
            })
            .child(env_style::tag(self.profile.environment))
            .when(self.effective_read_only(), |this| {
                this.child(Tag::danger().small().child("READ-ONLY"))
            });

        let actions = h_flex()
            .id("mongo-actions")
            .debug_selector(|| "mongo-actions".to_string())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(self.tab_button(MongoTabMode::Find, cx))
            .child(self.tab_button(MongoTabMode::Aggregate, cx))
            .child(
                Button::new("mongo-run")
                    .debug_selector(|| "mongo-run".to_string())
                    .primary()
                    .small()
                    .icon(Lucide::Play)
                    .label(format!("Run {}", shortcuts::label(shortcuts::RUN_QUERY)))
                    .loading(self.running)
                    .disabled(!can_run)
                    .tooltip(format!(
                        "Run the current query ({})",
                        shortcuts::label(shortcuts::RUN_QUERY)
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.run_query(window, cx))),
            )
            .child(
                Button::new("mongo-stop")
                    .debug_selector(|| "mongo-stop".to_string())
                    .danger()
                    .outline()
                    .small()
                    .label("Stop")
                    .disabled(!self.running)
                    .tooltip("Cancel the running query")
                    .on_click(cx.listener(|this, _, _, cx| this.cancel_running(cx))),
            )
            .child(div().flex_1().min_w_0())
            .child(self.view_button(ResultView::Table, "Table", "mongo-view-table", cx))
            .child(self.view_button(ResultView::Json, "JSON", "mongo-view-json", cx))
            .child(
                Button::new("mongo-new")
                    .debug_selector(|| "mongo-new".to_string())
                    .ghost()
                    .small()
                    .label("New")
                    .disabled(!can_new)
                    .tooltip("Insert a new document")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_new_document(window, cx)),
                    ),
            )
            .child(
                Button::new("mongo-edit")
                    .debug_selector(|| "mongo-edit".to_string())
                    .ghost()
                    .small()
                    .label("Edit")
                    .disabled(!can_edit)
                    .tooltip("Edit the selected document")
                    .on_click(
                        cx.listener(|this, _, window, cx| this.open_edit_document(window, cx)),
                    ),
            )
            .child(
                Button::new("mongo-delete")
                    .debug_selector(|| "mongo-delete".to_string())
                    .danger()
                    .ghost()
                    .small()
                    .icon(Lucide::Trash)
                    .label("Delete")
                    .disabled(!can_delete)
                    .tooltip("Delete the selected document")
                    .on_click(cx.listener(|this, _, window, cx| this.delete_selected(window, cx))),
            )
            .when(self.running || self.mutating, |this| {
                this.child(Spinner::new().xsmall())
            });

        v_flex()
            .id("mongo-toolbar")
            .debug_selector(|| "mongo-toolbar".to_string())
            .w_full()
            .flex_shrink_0()
            .child(header)
            .child(actions)
            .into_any_element()
    }

    fn render_query_inputs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        match self.mode {
            MongoTabMode::Find => h_flex()
                .id("mongo-find-inputs")
                .debug_selector(|| "mongo-find-inputs".to_string())
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .px_2()
                .py_1p5()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .font_family(theme.mono_font_family.clone())
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Filter"),
                )
                .child(
                    div()
                        .id("mongo-filter")
                        .debug_selector(|| "mongo-filter".to_string())
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.filter_input).small().w_full()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Sort"),
                )
                .child(
                    div()
                        .id("mongo-sort")
                        .debug_selector(|| "mongo-sort".to_string())
                        .w(px(180.))
                        .child(Input::new(&self.sort_input).small().w_full()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Projection"),
                )
                .child(
                    div()
                        .id("mongo-projection")
                        .debug_selector(|| "mongo-projection".to_string())
                        .w(px(180.))
                        .child(Input::new(&self.projection_input).small().w_full()),
                )
                .into_any_element(),
            MongoTabMode::Aggregate => v_flex()
                .id("mongo-aggregate-inputs")
                .debug_selector(|| "mongo-aggregate-inputs".to_string())
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .px_2()
                .py_1p5()
                .gap_1()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Aggregate pipeline JSON"),
                )
                .child(
                    div()
                        .id("mongo-pipeline")
                        .debug_selector(|| "mongo-pipeline".to_string())
                        .w_full()
                        .font_family(theme.mono_font_family.clone())
                        .child(
                            Textarea::new(&self.pipeline_editor)
                                .small()
                                .w_full()
                                .h(px(110.)),
                        ),
                )
                .into_any_element(),
        }
    }

    fn render_editor(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = self.editor.as_ref()?;
        let theme = cx.theme().clone();
        let mode = editor.mode.clone();
        let loading = editor.loading;
        let valid = editor.valid;
        let error = editor.error.clone();
        let editor_entity = editor.editor.clone();
        let title = match &mode {
            EditorMode::New => "New document".to_string(),
            EditorMode::Edit { id_ejson } => format!("Edit document {}", short_id(id_ejson)),
        };

        Some(
            v_flex()
                .id("mongo-editor")
                .debug_selector(|| "mongo-editor".to_string())
                .w_full()
                .min_w_0()
                .flex_shrink_0()
                .gap_2()
                .p_2()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.3))
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.foreground)
                                .child(title),
                        )
                        .when(loading, |this| this.child(Spinner::new().xsmall()))
                        .child(
                            Button::new("mongo-editor-cancel")
                                .debug_selector(|| "mongo-editor-cancel".to_string())
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| this.close_editor(cx))),
                        )
                        .child(
                            Button::new("mongo-editor-save")
                                .debug_selector(|| "mongo-editor-save".to_string())
                                .primary()
                                .xsmall()
                                .label(match mode {
                                    EditorMode::New => "Insert",
                                    EditorMode::Edit { .. } => "Replace",
                                })
                                .disabled(loading || !valid || self.effective_read_only())
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.save_editor(window, cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("mongo-editor-input")
                        .debug_selector(|| "mongo-editor-input".to_string())
                        .w_full()
                        .font_family(theme.mono_font_family.clone())
                        .child(
                            Textarea::new(&editor_entity)
                                .small()
                                .w_full()
                                .h(px(180.))
                                .readonly(loading),
                        ),
                )
                .when_some(error, |this, error| {
                    this.child(
                        div()
                            .id("mongo-editor-error")
                            .debug_selector(|| "mongo-editor-error".to_string())
                            .text_xs()
                            .text_color(theme.danger)
                            .child(error),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_landing(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let status = self.session_status(cx);
        let connected = status == ConnectionStatus::Ready;
        v_flex()
            .id("mongo-landing")
            .debug_selector(|| "mongo-landing".to_string())
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(service_brand_icon(ServiceKind::MongoDb, px(36.)))
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child("Select a collection"),
            )
            .child(
                div()
                    .max_w(px(420.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        "Pick a collection from the Explorer to browse documents, run aggregations and edit records.",
                    ),
            )
            .when(status == ConnectionStatus::Connecting, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Connecting…"),
                        ),
                )
            })
            .when(!connected && status != ConnectionStatus::Connecting, |this| {
                this.child(
                    Button::new("mongo-connect")
                        .debug_selector(|| "mongo-connect".to_string())
                        .primary()
                        .small()
                        .icon(Lucide::Plug)
                        .label("Connect")
                        .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
                )
            })
            .into_any_element()
    }

    fn render_json_results(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let selected_row = self.table.selected_row(cx);
        let mut cards = Vec::with_capacity(self.documents.len());
        for (index, doc) in self.documents.iter().enumerate() {
            let pretty = pretty_relaxed_json(&doc.relaxed);
            let highlighted = highlight_text(&pretty, "json", &theme);
            let is_selected = selected_row == Some(index);
            let entity = cx.entity().downgrade();
            let id = doc.id.clone();
            cards.push(
                v_flex()
                    .id(("mongo-json-doc", index))
                    .debug_selector(move || format!("mongo-json-doc-{index}"))
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(if is_selected {
                        theme.primary
                    } else {
                        theme.border
                    })
                    .when(is_selected, |this| this.bg(theme.primary.opacity(0.06)))
                    .when(!is_selected, |this| this.bg(theme.secondary.opacity(0.25)))
                    .cursor_pointer()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("Document {}", index + 1)),
                            )
                            .child(div().flex_1().min_w_0())
                            .when_some(id, |this, id| {
                                this.child(
                                    div()
                                        .max_w(px(420.))
                                        .truncate()
                                        .whitespace_nowrap()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(id),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id(("mongo-json-body", index))
                            .w_full()
                            .min_w_0()
                            .overflow_x_scroll()
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .child(highlighted),
                    )
                    .on_click(move |_, _, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            this.table.select_row(index, cx);
                            cx.notify();
                        });
                    })
                    .into_any_element(),
            );
        }

        v_flex()
            .id("mongo-json-results")
            .debug_selector(|| "mongo-json-results".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{} documents", self.documents.len())),
                    )
                    .child(div().flex_1().min_w_0())
                    .child(
                        Button::new("mongo-copy-json")
                            .debug_selector(|| "mongo-copy-json".to_string())
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Copy)
                            .label("Copy JSON")
                            .on_click(cx.listener(|this, _, _, cx| this.copy_json(cx))),
                    ),
            )
            .child(
                div()
                    .id("mongo-json-scroll")
                    .debug_selector(|| "mongo-json-scroll".to_string())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .overflow_y_scroll()
                    .p_2()
                    .child(v_flex().w_full().min_w_0().gap_2().children(cards)),
            )
            .into_any_element()
    }

    fn render_results(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        if !self.result_loaded {
            let message = if self.running {
                "Running query…"
            } else if self.mode == MongoTabMode::Aggregate {
                "Run the pipeline to see documents."
            } else {
                "Run a query to see documents."
            };
            return v_flex()
                .id("mongo-results-empty")
                .debug_selector(|| "mongo-results-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .when(self.running, |this| this.child(Spinner::new().small()))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(message),
                )
                .into_any_element();
        }

        if self.documents.is_empty() {
            let message = if self.result_mode == Some(MongoTabMode::Aggregate) {
                "No documents returned by the pipeline."
            } else {
                "No documents match the query."
            };
            return v_flex()
                .id("mongo-results-empty")
                .debug_selector(|| "mongo-results-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(message),
                )
                .into_any_element();
        }

        match self.result_view {
            ResultView::Table => {
                let table = DataTable::new(self.table.state())
                    .stripe(true)
                    .bordered(false)
                    .scrollbar_visible(true, true);
                div()
                    .id("mongo-table-results")
                    .debug_selector(|| "mongo-table-results".to_string())
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .key_context("SqlResultGrid")
                    .child(table)
                    .into_any_element()
            }
            ResultView::Json => self.render_json_results(cx),
        }
    }

    fn render_pagination(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let range = range_label(
            self.page,
            self.page_size,
            self.documents.len(),
            self.total,
            self.total_is_estimate,
        );
        h_flex()
            .id("mongo-pagination")
            .debug_selector(|| "mongo-pagination".to_string())
            .w_full()
            .flex_shrink_0()
            .px_2()
            .py_1()
            .gap_2()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .child(
                Button::new("mongo-prev")
                    .debug_selector(|| "mongo-prev".to_string())
                    .ghost()
                    .xsmall()
                    .label("‹ Prev")
                    .disabled(self.page == 0 || self.running || self.mutating)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.page > 0 {
                            this.run_query_at_page(this.page - 1, window, cx);
                        }
                    })),
            )
            .child(
                Button::new("mongo-next")
                    .debug_selector(|| "mongo-next".to_string())
                    .ghost()
                    .xsmall()
                    .label("Next ›")
                    .disabled(!self.has_more || self.running || self.mutating)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.has_more {
                            this.run_query_at_page(this.page + 1, window, cx);
                        }
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Page size"),
            )
            .child(
                div()
                    .id("mongo-page-size")
                    .debug_selector(|| "mongo-page-size".to_string())
                    .w(px(72.))
                    .child(
                        Select::new(&self.page_size_select)
                            .small()
                            .w(px(72.))
                            .menu_width(px(100.))
                            .accessibility_label("MongoDB page size"),
                    ),
            )
            .child(
                div()
                    .id("mongo-range")
                    .debug_selector(|| "mongo-range".to_string())
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(range),
            )
            .child(div().flex_1().min_w_0())
            .child(
                div()
                    .id("mongo-elapsed")
                    .debug_selector(|| "mongo-elapsed".to_string())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{} ms", self.elapsed_ms)),
            )
            .into_any_element()
    }

    fn render_banner(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        if self.missing {
            return Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .text_sm()
                    .text_color(theme.danger)
                    .child("This connection profile was deleted.")
                    .into_any_element(),
            );
        }
        match self.session_status(cx) {
            ConnectionStatus::Failed(message) => Some(
                h_flex()
                    .gap_2()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .border_b_1()
                    .border_color(theme.danger)
                    .child(Icon::from(Lucide::TriangleAlert))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(theme.danger)
                            .child(message),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Connecting => Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_1p5()
                    .flex_shrink_0()
                    .bg(theme.secondary.opacity(0.4))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Spinner::new().xsmall())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Connecting to {}…", self.profile.name)),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Idle | ConnectionStatus::Ready => None,
        }
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.database.is_none() || self.collection.is_none() {
            return self.render_landing(cx);
        }
        let inputs = self.render_query_inputs(cx);
        let editor = self.render_editor(cx);
        let results = self.render_results(cx);
        let pagination = self.result_loaded.then(|| self.render_pagination(cx));

        v_flex()
            .id("mongo-body")
            .debug_selector(|| "mongo-body".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(inputs)
            .when_some(editor, |this, editor| this.child(editor))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .child(results),
            )
            .when_some(pagination, |this, pagination| this.child(pagination))
            .into_any_element()
    }

    fn render_status(&self, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let mut strip = h_flex()
            .id("mongo-status")
            .debug_selector(|| "mongo-status".to_string())
            .gap_2()
            .items_center()
            .px_2()
            .h(px(26.))
            .w_full()
            .flex_shrink_0()
            .overflow_hidden()
            .bg(theme.secondary.opacity(0.5))
            .border_t_1()
            .border_color(theme.border)
            .text_xs();

        if let Some(status) = &self.status {
            let color = if status.is_error {
                theme.danger
            } else {
                theme.muted_foreground
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(color)
                    .child(status.text.clone()),
            );
        } else {
            let text = match self.session_status(cx) {
                ConnectionStatus::Ready => "Ready".to_string(),
                ConnectionStatus::Connecting => "Connecting…".to_string(),
                ConnectionStatus::Idle | ConnectionStatus::Failed(_) => "Not connected".to_string(),
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(text),
            );
        }

        strip
            .when_some(self.collection.clone(), |this, collection| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground)
                        .child(collection),
                )
            })
            .into_any_element()
    }

    /// Returns the current editor text for tests and automation.
    pub fn editor_text(&self, cx: &App) -> Option<String> {
        self.editor
            .as_ref()
            .map(|editor| editor.editor.read(cx).value().to_string())
    }

    /// Returns whether the open editor is currently valid.
    pub fn editor_valid(&self) -> Option<bool> {
        self.editor
            .as_ref()
            .map(|editor| editor.valid && !editor.loading)
    }

    /// Whether a find/aggregate request is running.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Current result documents.
    pub fn documents(&self) -> &[DocumentRow] {
        &self.documents
    }
}

impl Focusable for MongoPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<MongoPanelEvent> for MongoPanel {}
impl EventEmitter<PanelEvent> for MongoPanel {}

impl BasePanel for MongoPanel {
    fn panel_name(&self) -> &'static str {
        "MongoPanel"
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active && self.needs_connect {
            self.needs_connect = false;
            self.connect(window, cx);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.stop_tasks(cx);
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, _| manager.release_lease(id));
        cx.emit(MongoPanelEvent::Closed(id));
    }
}

impl DockPanel for MongoPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(
            self.collection
                .clone()
                .unwrap_or_else(|| self.profile.name.clone()),
        ))
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().is_dark();
        let label = self
            .collection
            .clone()
            .unwrap_or_else(|| self.profile.name.clone());
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .when_some(self.profile.color, |this, color| {
                this.child(connection_color::swatch(color, is_dark))
            })
            .child(label)
    }
}

impl Render for MongoPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(cx);
        let body = self.render_body(cx);
        let banner = self.render_banner(cx);
        let status = self.render_status(cx);

        v_flex()
            .id("mongo-panel")
            .debug_selector(|| "mongo-panel".to_string())
            .key_context("MongoPanel")
            .track_focus(&self.focus_handle)
            .on_action(
                cx.listener(|this, _: &RunMongoQuery, window, cx| this.run_query(window, cx)),
            )
            .on_action(cx.listener(|this, _: &StopMongoQuery, _, cx| this.cancel_running(cx)))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(toolbar)
            .when_some(banner, |this, banner| this.child(banner))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .child(body),
            )
            .child(status)
    }
}

fn endpoint_identity_for(profile: &ConnectionProfile) -> MongoEndpointIdentity {
    MongoEndpointIdentity {
        kind: profile.kind,
        host: profile.host.clone(),
        port: profile.port,
        auth: profile.auth.clone(),
        database: profile.database.clone(),
        auth_source: profile.auth_source.clone(),
        tls: profile.tls,
        environment: profile.environment,
        read_only: profile.read_only,
    }
}

/// Validates that `input` is a JSON object (a MongoDB document).
pub(crate) fn validate_document_json(input: &str) -> Result<(), String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Document must be a JSON object".to_string());
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(_)) => Ok(()),
        Ok(_) => Err("Document must be a JSON object".to_string()),
        Err(error) => Err(format!("Invalid JSON: {error}")),
    }
}

/// Builds the result table of one page of Extended JSON documents.
pub(crate) fn tabular_result_from_documents(documents: &[DocumentRow]) -> TabularResult {
    let parsed: Vec<Option<Map<String, Value>>> = documents
        .iter()
        .map(|row| match serde_json::from_str::<Value>(&row.relaxed) {
            Ok(Value::Object(map)) => Some(map),
            _ => None,
        })
        .collect();

    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    for map in parsed.iter().flatten() {
        for key in map.keys() {
            if seen.insert(key.clone()) {
                keys.push(key.clone());
            }
        }
    }
    if let Some(position) = keys.iter().position(|key| key == "_id") {
        let id = keys.remove(position);
        keys.insert(0, id);
    }
    if keys.is_empty() && !documents.is_empty() {
        keys.push("document".to_string());
    }

    let columns = keys
        .iter()
        .map(|key| ColumnMeta {
            name: key.clone(),
            type_name: None,
            nullable: Some(true),
        })
        .collect();

    let rows = documents
        .iter()
        .zip(parsed.iter())
        .map(|(document, map)| {
            if keys.len() == 1 && keys[0] == "document" && map.is_none() {
                return vec![CellValue::other(document.relaxed.clone())];
            }
            keys.iter()
                .map(|key| {
                    map.as_ref()
                        .and_then(|map| map.get(key))
                        .map(json_to_cell_value)
                        .unwrap_or(CellValue::Null)
                })
                .collect()
        })
        .collect();

    TabularResult::new(columns, rows)
}

/// Converts one relaxed Extended JSON value into a display cell.
pub(crate) fn json_to_cell_value(value: &Value) -> CellValue {
    match value {
        Value::Null => CellValue::Null,
        Value::Bool(value) => CellValue::Bool(*value),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                CellValue::Int(integer)
            } else if number.is_u64() {
                CellValue::other(number.to_string())
            } else if let Some(float) = number.as_f64() {
                CellValue::Float(float)
            } else {
                CellValue::other(number.to_string())
            }
        }
        Value::String(text) => CellValue::text(text.clone()),
        Value::Array(_) => CellValue::other(compact_json(value)),
        Value::Object(map) => match format_ejson_typed(map) {
            Some(rendered) => CellValue::other(rendered),
            None => CellValue::other(compact_json(value)),
        },
    }
}

fn format_ejson_typed(map: &Map<String, Value>) -> Option<String> {
    if map.len() != 1 {
        return None;
    }
    let (key, value) = map.iter().next()?;
    match key.as_str() {
        "$oid" => value.as_str().map(|id| format!("ObjectId({id})")),
        "$date" => Some(format!("Date({})", ejson_date_text(value))),
        "$numberDecimal" => value.as_str().map(|number| format!("Decimal({number})")),
        "$uuid" => value.as_str().map(|uuid| format!("UUID({uuid})")),
        "$binary" => Some(format!("BinData({})", ejson_binary_text(value))),
        "$numberLong" | "$numberInt" | "$numberDouble" => value
            .as_str()
            .map(str::to_string)
            .or_else(|| Some(compact_json(value))),
        "$timestamp" => Some(format!("Timestamp({})", compact_json(value))),
        "$regularExpression" => Some(format!("Regex({})", compact_json(value))),
        _ => None,
    }
}

fn ejson_date_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Object(map) => map
            .get("$numberLong")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| map.get("$numberLong").map(compact_json))
            .unwrap_or_else(|| compact_json(value)),
        _ => compact_json(value),
    }
}

fn ejson_binary_text(value: &Value) -> String {
    if let Value::Object(map) = value {
        let base64 = map.get("base64").and_then(Value::as_str).unwrap_or("?");
        let subtype = map.get("subType").and_then(Value::as_str).unwrap_or("00");
        format!("{subtype}, {base64}")
    } else {
        compact_json(value)
    }
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

/// Pretty-prints a relaxed EJSON document for the JSON result view.
pub(crate) fn pretty_relaxed_json(relaxed: &str) -> String {
    match serde_json::from_str::<Value>(relaxed) {
        Ok(value) => serde_json::to_string_pretty(&value).unwrap_or_else(|_| relaxed.to_string()),
        Err(_) => relaxed.to_string(),
    }
}

/// Builds the proof-of-target `_id` filter used when editing a document.
fn id_filter_json(id_ejson: &str) -> Value {
    let id_value: Value =
        serde_json::from_str(id_ejson).unwrap_or_else(|_| Value::String(id_ejson.to_string()));
    let mut eq = Map::new();
    eq.insert("$eq".to_string(), id_value);
    let mut filter = Map::new();
    filter.insert("_id".to_string(), Value::Object(eq));
    Value::Object(filter)
}

fn command_preview(
    operation: &str,
    database: &str,
    collection: &str,
    extra: impl IntoIterator<Item = (String, Value)>,
) -> String {
    let mut map = Map::new();
    map.insert(
        "operation".to_string(),
        Value::String(operation.to_string()),
    );
    map.insert("database".to_string(), Value::String(database.to_string()));
    map.insert(
        "collection".to_string(),
        Value::String(collection.to_string()),
    );
    for (key, value) in extra {
        map.insert(key, value);
    }
    serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default()
}

fn insert_preview(database: &str, collection: &str, doc_json: &str) -> String {
    let document = serde_json::from_str::<Value>(doc_json).unwrap_or(Value::Null);
    command_preview(
        "insertOne",
        database,
        collection,
        [("document".to_string(), document)],
    )
}

fn replace_preview(database: &str, collection: &str, id_ejson: &str, doc_json: &str) -> String {
    let document = serde_json::from_str::<Value>(doc_json).unwrap_or(Value::Null);
    let filter = id_filter_json(id_ejson);
    command_preview(
        "replaceOne",
        database,
        collection,
        [
            ("filter".to_string(), filter),
            ("replacement".to_string(), document),
        ],
    )
}

fn delete_preview(database: &str, collection: &str, id_ejson: &str) -> String {
    let filter = id_filter_json(id_ejson);
    command_preview(
        "deleteOne",
        database,
        collection,
        [("filter".to_string(), filter)],
    )
}

fn aggregate_preview(database: &str, collection: &str, pipeline: &str) -> String {
    let pipeline = serde_json::from_str::<Value>(pipeline).unwrap_or(Value::Null);
    command_preview(
        "aggregate",
        database,
        collection,
        [("pipeline".to_string(), pipeline)],
    )
}

fn short_id(id: &str) -> String {
    const MAX: usize = 48;
    if id.chars().count() <= MAX {
        id.to_string()
    } else {
        let mut short: String = id.chars().take(MAX).collect();
        short.push('…');
        short
    }
}

fn format_count(value: u64) -> String {
    let raw = value.to_string();
    let mut formatted = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, ch) in raw.chars().enumerate() {
        if index > 0 && (raw.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted
}

/// Formats the pagination footer range label.
pub(crate) fn range_label(
    page: u64,
    page_size: u32,
    count: usize,
    total: Option<u64>,
    total_is_estimate: bool,
) -> String {
    let start = page.saturating_mul(u64::from(page_size)).saturating_add(1);
    let end = page
        .saturating_mul(u64::from(page_size))
        .saturating_add(count as u64);
    let range = if count == 0 {
        "0".to_string()
    } else {
        format!("{}–{}", format_count(start), format_count(end))
    };
    match total {
        Some(total) if total_is_estimate => format!("{range} of ~{}", format_count(total)),
        Some(total) => format!("{range} of {}", format_count(total)),
        None => range,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::Root;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::component::dock::BasePanel as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, TestAppContext, VisualTestContext};
    use kestrel_core::{
        AuthMethod, CellValue, CollectionIndexInfo, CollectionRef, CollectionType,
        ConnectionProfile, ConnectionProvider, CoreError, CoreResult, DocumentAggregateRequest,
        DocumentFindRequest, DocumentPage, DocumentProvider, DocumentRow, Environment,
        ProviderFactory, SecretKey, SecretStore, ServiceKind,
    };
    use uuid::Uuid;

    use super::{
        MongoPanel, MongoTabMode, STOPPED_NOTICE, STOPPED_WRITE_NOTICE, range_label,
        tabular_result_from_documents,
    };
    use crate::connections::{ConnectionManager, ConnectionStatus};
    use crate::panels::test_support;
    use crate::state::ProfilesModel;

    const FULL_ID: &str = r#"{"$oid":"64b000000000000000000001"}"#;
    const FULL_CANONICAL: &str = r#"{"_id":{"$oid":"64b000000000000000000001"},"name":"Ayla","email":"ayla@shop.test","secret":"full-canonical","total":{"$numberDecimal":"19.99"}}"#;
    const PROJECTED_CANONICAL: &str =
        r#"{"_id":{"$oid":"64b000000000000000000001"},"name":"Ayla"}"#;
    const PROJECTED_RELAXED: &str = r#"{"_id":{"$oid":"64b000000000000000000001"},"name":"Ayla"}"#;

    #[derive(Debug, Default)]
    struct RecordedFind {
        filter: Option<String>,
        projection: Option<String>,
        limit: u32,
        skip: u64,
    }

    #[derive(Default)]
    struct DocCalls {
        finds: Mutex<Vec<RecordedFind>>,
        aggregates: Mutex<Vec<DocumentAggregateRequest>>,
        inserts: Mutex<Vec<(String, String, String)>>,
        replaces: Mutex<Vec<(String, String, String, String)>>,
        deletes: Mutex<Vec<(String, String, String)>>,
        block: AtomicBool,
    }

    struct FakeDocument {
        profile: ConnectionProfile,
        calls: Arc<DocCalls>,
    }

    #[async_trait]
    impl ConnectionProvider for FakeDocument {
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
    impl DocumentProvider for FakeDocument {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["shop".to_string()])
        }

        async fn list_collections(&self, _database: &str) -> CoreResult<Vec<CollectionRef>> {
            Ok(vec![CollectionRef {
                name: "orders".to_string(),
                collection_type: CollectionType::Collection,
                doc_count_estimate: Some(12_430),
            }])
        }

        async fn list_indexes(
            &self,
            _database: &str,
            _collection: &str,
        ) -> CoreResult<Vec<CollectionIndexInfo>> {
            Ok(Vec::new())
        }

        async fn find_documents(&self, request: DocumentFindRequest) -> CoreResult<DocumentPage> {
            self.calls.finds.lock().unwrap().push(RecordedFind {
                filter: request.filter.clone(),
                projection: request.projection.clone(),
                limit: request.limit,
                skip: request.skip,
            });
            if request
                .filter
                .as_deref()
                .is_some_and(|filter| filter.contains("\"slow\""))
                && self.calls.block.load(Ordering::SeqCst)
            {
                if let Some(token) = request.cancel {
                    token.cancelled().await;
                }
                return Err(CoreError::Cancelled);
            }
            if request
                .filter
                .as_deref()
                .is_some_and(|filter| filter.contains("\"_id\""))
            {
                return Ok(DocumentPage {
                    documents: vec![DocumentRow {
                        canonical: FULL_CANONICAL.to_string(),
                        relaxed: FULL_CANONICAL.to_string(),
                        id: Some(FULL_ID.to_string()),
                    }],
                    has_more: false,
                    total: Some(1),
                    total_is_estimate: false,
                    elapsed_ms: 3,
                });
            }
            if request.projection.is_some() {
                return Ok(DocumentPage {
                    documents: vec![DocumentRow {
                        canonical: PROJECTED_CANONICAL.to_string(),
                        relaxed: PROJECTED_RELAXED.to_string(),
                        id: Some(FULL_ID.to_string()),
                    }],
                    has_more: false,
                    total: Some(1),
                    total_is_estimate: false,
                    elapsed_ms: 2,
                });
            }
            Ok(DocumentPage {
                documents: vec![
                    DocumentRow {
                        canonical: r#"{"_id":{"$oid":"64b000000000000000000001"},"name":"Ayla","createdAt":{"$date":{"$numberLong":"1700000000000"}},"total":{"$numberDecimal":"19.99"},"nested":{"a":1}}"#.to_string(),
                        relaxed: r#"{"_id":{"$oid":"64b000000000000000000001"},"name":"Ayla","createdAt":{"$date":"2024-01-01T00:00:00Z"},"total":{"$numberDecimal":"19.99"},"nested":{"a":1}}"#.to_string(),
                        id: Some(FULL_ID.to_string()),
                    },
                    DocumentRow {
                        canonical: r#"{"_id":{"$oid":"64b000000000000000000002"},"name":"Bora"}"#.to_string(),
                        relaxed: r#"{"_id":{"$oid":"64b000000000000000000002"},"name":"Bora"}"#.to_string(),
                        id: Some(r#"{"$oid":"64b000000000000000000002"}"#.to_string()),
                    },
                ],
                has_more: true,
                total: Some(12_430),
                total_is_estimate: true,
                elapsed_ms: 18,
            })
        }

        async fn aggregate(&self, request: DocumentAggregateRequest) -> CoreResult<DocumentPage> {
            let pipeline = request.pipeline.clone();
            let cancel = request.cancel.clone();
            self.calls.aggregates.lock().unwrap().push(request);
            if pipeline.contains("\"slow\"") && self.calls.block.load(Ordering::SeqCst) {
                if let Some(token) = cancel {
                    token.cancelled().await;
                }
                return Err(CoreError::Cancelled);
            }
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
            database: &str,
            collection: &str,
            doc_json: &str,
        ) -> CoreResult<String> {
            self.calls.inserts.lock().unwrap().push((
                database.to_string(),
                collection.to_string(),
                doc_json.to_string(),
            ));
            Ok(r#"{"$oid":"64b000000000000000000999"}"#.to_string())
        }

        async fn replace_document(
            &self,
            database: &str,
            collection: &str,
            id_ejson: &str,
            doc_json: &str,
        ) -> CoreResult<()> {
            self.calls.replaces.lock().unwrap().push((
                database.to_string(),
                collection.to_string(),
                id_ejson.to_string(),
                doc_json.to_string(),
            ));
            Ok(())
        }

        async fn delete_document(
            &self,
            database: &str,
            collection: &str,
            id_ejson: &str,
        ) -> CoreResult<bool> {
            self.calls.deletes.lock().unwrap().push((
                database.to_string(),
                collection.to_string(),
                id_ejson.to_string(),
            ));
            Ok(true)
        }
    }

    struct FakeDocumentFactory {
        calls: Arc<DocCalls>,
    }

    #[async_trait]
    impl ProviderFactory for FakeDocumentFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::MongoDb
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(FakeDocument {
                profile: profile.clone(),
                calls: self.calls.clone(),
            }))
        }
    }

    fn profile(environment: Environment, read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "catalog",
            ServiceKind::MongoDb,
            environment,
            "mongo.test",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile.database = Some("shop".to_string());
        profile.read_only = read_only;
        profile
    }

    fn build_panel(
        cx: &mut TestAppContext,
        profile: ConnectionProfile,
        collection_type: CollectionType,
    ) -> (Entity<MongoPanel>, Arc<DocCalls>, &mut VisualTestContext) {
        let calls = Arc::new(DocCalls::default());
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeDocumentFactory {
                    calls: calls.clone(),
                }),
            )
        });
        let captured: Rc<RefCell<Option<Entity<MongoPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                MongoPanel::for_collection(
                    profile.clone(),
                    profiles,
                    connections,
                    "shop".to_string(),
                    "orders".to_string(),
                    collection_type,
                    window,
                    cx,
                )
            });
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the Mongo panel");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        (panel, calls, vcx)
    }

    fn build_restored_panel<'a>(
        cx: &'a mut TestAppContext,
        profile: ConnectionProfile,
        view: bool,
        mode: MongoTabMode,
        pipeline: &str,
    ) -> (Entity<MongoPanel>, Arc<DocCalls>, &'a mut VisualTestContext) {
        let calls = Arc::new(DocCalls::default());
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeDocumentFactory {
                    calls: calls.clone(),
                }),
            )
        });
        let captured: Rc<RefCell<Option<Entity<MongoPanel>>>> = Rc::default();
        let capture = captured.clone();
        let pipeline = pipeline.to_string();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                MongoPanel::restored(
                    profile.clone(),
                    profiles,
                    connections,
                    Some("shop".to_string()),
                    Some("orders".to_string()),
                    view,
                    mode,
                    String::new(),
                    String::new(),
                    String::new(),
                    pipeline.clone(),
                    window,
                    cx,
                )
            });
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the restored Mongo panel");
        (panel, calls, vcx)
    }

    #[track_caller]
    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
        assert!(ready(cx), "the Mongo panel did not settle");
    }

    fn click_id(vcx: &mut VisualTestContext, id: &'static str) {
        vcx.update(|window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        });
        vcx.run_until_parked();
    }

    fn button_disabled(vcx: &mut VisualTestContext, id: &'static str) -> bool {
        vcx.update(|window, _| {
            window
                .try_find(id)
                .is_some_and(|snapshot| snapshot.disabled() == Some(true))
        })
    }

    fn has_active_dialog(vcx: &mut VisualTestContext) -> bool {
        vcx.update(|window, cx| {
            window.render_frame(cx);
            window.has_active_dialog(cx)
        })
    }

    fn run_find(vcx: &mut VisualTestContext, panel: &Entity<MongoPanel>) {
        click_id(vcx, "mongo-run");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.result_loaded && !panel.running)
        });
    }

    fn select_row(vcx: &mut VisualTestContext, panel: &Entity<MongoPanel>, row: usize) {
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.table.select_row(row, cx));
        });
        vcx.run_until_parked();
    }

    fn set_pipeline(vcx: &mut VisualTestContext, panel: &Entity<MongoPanel>, pipeline: &str) {
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.pipeline_editor.update(cx, |state, cx| {
                    state.set_value(pipeline.to_string(), window, cx);
                });
            });
        });
        vcx.run_until_parked();
    }

    fn set_filter(vcx: &mut VisualTestContext, panel: &Entity<MongoPanel>, filter: &str) {
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.filter_input.update(cx, |state, cx| {
                    state.set_value(filter.to_string(), window, cx);
                });
            });
        });
        vcx.run_until_parked();
    }

    #[test]
    fn tabular_result_puts_id_first_and_formats_ejson_values() {
        let documents = vec![
            DocumentRow {
                canonical: "{}".to_string(),
                relaxed: r#"{"name":"Ayla","_id":{"$oid":"abc"},"created":{"$date":"2024-01-01T00:00:00Z"},"price":{"$numberDecimal":"19.99"},"uuid":{"$uuid":"9c5b94b1-35ad-49bb-b118-8e8fc34c2a9e"},"blob":{"$binary":{"base64":"AQID","subType":"00"}},"nested":{"a":1},"tags":["x","y"]}"#.to_string(),
                id: Some(r#"{"$oid":"abc"}"#.to_string()),
            },
            DocumentRow {
                canonical: "{}".to_string(),
                relaxed: r#"{"extra":true,"name":"Bora","_id":{"$oid":"def"}}"#.to_string(),
                id: Some(r#"{"$oid":"def"}"#.to_string()),
            },
        ];
        let result = tabular_result_from_documents(&documents);
        let columns: Vec<&str> = result
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(columns[0], "_id", "{columns:?}");
        assert_eq!(columns.len(), 9, "{columns:?}");
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], CellValue::other("ObjectId(abc)"));
        let value = |name: &str| {
            let index = columns.iter().position(|column| *column == name).unwrap();
            result.rows[0][index].clone()
        };
        assert_eq!(
            value("created"),
            CellValue::other("Date(2024-01-01T00:00:00Z)")
        );
        assert_eq!(value("price"), CellValue::other("Decimal(19.99)"));
        assert_eq!(
            value("uuid"),
            CellValue::other("UUID(9c5b94b1-35ad-49bb-b118-8e8fc34c2a9e)")
        );
        assert_eq!(value("blob"), CellValue::other("BinData(00, AQID)"));
        assert_eq!(value("nested"), CellValue::other(r#"{"a":1}"#));
        assert_eq!(value("tags"), CellValue::other(r#"["x","y"]"#));
        let extra = columns
            .iter()
            .position(|column| *column == "extra")
            .unwrap();
        assert_eq!(result.rows[0][extra], CellValue::Null);
        assert_eq!(result.rows[1][extra], CellValue::Bool(true));
        let name = columns.iter().position(|column| *column == "name").unwrap();
        assert_eq!(result.rows[1][name], CellValue::text("Bora"));
    }

    #[test]
    fn pagination_ranges_format_estimate_exact_and_unknown_totals() {
        assert_eq!(
            range_label(0, 50, 50, Some(12_430), true),
            "1–50 of ~12,430"
        );
        assert_eq!(range_label(0, 50, 42, Some(42), false), "1–42 of 42");
        assert_eq!(range_label(0, 50, 50, None, false), "1–50");
        assert_eq!(range_label(1, 25, 12, Some(37), false), "26–37 of 37");
    }

    #[gpui_kit::test]
    fn read_only_disables_crud_and_blocks_write_pipelines(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Dev, true),
            CollectionType::Collection,
        );
        run_find(vcx, &panel);
        select_row(vcx, &panel, 0);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_disabled(vcx, "mongo-new"));
        assert!(button_disabled(vcx, "mongo-edit"));
        assert!(button_disabled(vcx, "mongo-delete"));

        click_id(vcx, "mongo-mode-aggregate");
        for pipeline in [
            r#"[{"$out":"archive"}]"#,
            r#"[{"$merge":{"into":"archive"}}]"#,
        ] {
            set_pipeline(vcx, &panel, pipeline);
            click_id(vcx, "mongo-run");
            vcx.run_until_parked();
            assert!(
                !has_active_dialog(vcx),
                "write pipeline must be blocked without a dialog"
            );
            let status = panel
                .read_with(vcx, |panel, _| panel.status.clone())
                .expect("read-only error status");
            assert!(status.is_error);
            assert!(status.text.contains("read-only"), "{}", status.text);
        }
        assert!(
            calls.aggregates.lock().unwrap().is_empty(),
            "no write pipeline may reach the provider in read-only mode"
        );
    }

    #[gpui_kit::test]
    fn view_collections_disable_edit_and_delete(cx: &mut TestAppContext) {
        let (panel, _calls, vcx) =
            build_panel(cx, profile(Environment::Dev, false), CollectionType::View);
        run_find(vcx, &panel);
        select_row(vcx, &panel, 0);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_disabled(vcx, "mongo-edit"));
        assert!(button_disabled(vcx, "mongo-delete"));
        assert!(button_disabled(vcx, "mongo-new"));
    }

    #[gpui_kit::test]
    fn restored_views_stay_read_only(cx: &mut TestAppContext) {
        let (panel, _calls, vcx) = build_restored_panel(
            cx,
            profile(Environment::Dev, false),
            true,
            MongoTabMode::Find,
            "",
        );
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_active(true, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(button_disabled(vcx, "mongo-new"));
        assert!(matches!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            crate::session::SavedTab::Document { view: true, .. }
        ));
    }

    #[gpui_kit::test]
    fn prod_insert_replace_delete_and_write_pipeline_require_confirmation(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Prod, false),
            CollectionType::Collection,
        );
        run_find(vcx, &panel);
        select_row(vcx, &panel, 0);

        // Insert is cancelled at the production dialog and never reaches the provider.
        click_id(vcx, "mongo-new");
        assert!(vcx.debug_bounds("mongo-editor").is_some());
        click_id(vcx, "mongo-editor-save");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        assert!(calls.inserts.lock().unwrap().is_empty());
        click_id(vcx, "prod-query-cancel");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_none());
        assert!(calls.inserts.lock().unwrap().is_empty());
        click_id(vcx, "mongo-editor-cancel");

        // Confirm an insert and verify it executes exactly once.
        click_id(vcx, "mongo-new");
        click_id(vcx, "mongo-editor-save");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        click_id(vcx, "prod-query-confirm");
        click_id(vcx, "prod-query-execute");
        // A successful insert also reloads the page, and Edit and Delete ignore clicks meanwhile.
        settle(vcx, |vcx| {
            !calls.inserts.lock().unwrap().is_empty()
                && panel.read_with(vcx, |panel, _| !panel.mutating && !panel.running)
        });
        assert_eq!(calls.inserts.lock().unwrap().len(), 1);

        // Replace requires the production dialog too.
        if panel.read_with(vcx, |panel, _| panel.editor.is_some()) {
            click_id(vcx, "mongo-editor-cancel");
        }
        select_row(vcx, &panel, 0);
        click_id(vcx, "mongo-edit");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.editor_valid() == Some(true))
        });
        click_id(vcx, "mongo-editor-save");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        assert!(calls.replaces.lock().unwrap().is_empty());
        click_id(vcx, "prod-query-cancel");
        assert!(calls.replaces.lock().unwrap().is_empty());
        click_id(vcx, "mongo-editor-cancel");

        // Delete shows an explicit warning and is cancelled without a provider call.
        select_row(vcx, &panel, 0);
        click_id(vcx, "mongo-delete");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        assert!(vcx.debug_bounds("prod-query-high-risk").is_some());
        assert!(calls.deletes.lock().unwrap().is_empty());
        click_id(vcx, "prod-query-cancel");
        assert!(calls.deletes.lock().unwrap().is_empty());

        // Aggregation writes require confirmation and show the explicit write-stage warning.
        click_id(vcx, "mongo-mode-aggregate");
        set_pipeline(vcx, &panel, r#"[{"$out":"archive"}]"#);
        click_id(vcx, "mongo-run");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());
        assert!(vcx.debug_bounds("prod-query-high-risk").is_some());
        assert!(calls.aggregates.lock().unwrap().is_empty());
        click_id(vcx, "prod-query-cancel");
        assert!(calls.aggregates.lock().unwrap().is_empty());
    }

    #[gpui_kit::test]
    fn mutating_profile_while_confirming_cancels_the_write(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Prod, false),
            CollectionType::Collection,
        );
        run_find(vcx, &panel);
        select_row(vcx, &panel, 0);
        click_id(vcx, "mongo-delete");
        assert!(vcx.debug_bounds("prod-query-confirm-dialog").is_some());

        let mut changed = panel.read_with(vcx, |panel, _| panel.profile().clone());
        changed.host = "other.mongo.test".to_string();
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.set_profile(changed, cx));
        });
        vcx.run_until_parked();
        click_id(vcx, "prod-query-confirm");
        click_id(vcx, "prod-query-execute");
        vcx.run_until_parked();

        assert!(
            calls.deletes.lock().unwrap().is_empty(),
            "changing the connection while confirming must abort the delete"
        );
        let status = panel
            .read_with(vcx, |panel, _| panel.status.clone())
            .expect("cancellation status");
        assert!(status.is_error);
        assert!(status.text.contains("cancelled"), "{}", status.text);
    }

    #[gpui_kit::test]
    fn changing_profile_endpoint_clears_documents_and_disables_delete(cx: &mut TestAppContext) {
        let (panel, _calls, vcx) = build_panel(
            cx,
            profile(Environment::Dev, false),
            CollectionType::Collection,
        );
        run_find(vcx, &panel);
        select_row(vcx, &panel, 0);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(!button_disabled(vcx, "mongo-delete"));
        assert!(!panel.read_with(vcx, |panel, _| panel.documents().is_empty()));

        let mut changed = panel.read_with(vcx, |panel, _| panel.profile().clone());
        changed.host = "other.mongo.test".to_string();
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.set_profile(changed, cx));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(panel.read_with(vcx, |panel, _| panel.documents().is_empty()));
        assert!(
            panel.read_with(vcx, |panel, cx| panel.table.selected_row(cx).is_none()),
            "selection from the old endpoint must be cleared"
        );
        assert!(button_disabled(vcx, "mongo-delete"));
    }

    #[gpui_kit::test]
    fn changing_profile_endpoint_closes_editor_without_replacing(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Dev, false),
            CollectionType::Collection,
        );
        run_find(vcx, &panel);
        select_row(vcx, &panel, 0);
        click_id(vcx, "mongo-edit");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.editor_valid() == Some(true))
        });

        let mut changed = panel.read_with(vcx, |panel, _| panel.profile().clone());
        changed.host = "other.mongo.test".to_string();
        vcx.update(|_, cx| {
            panel.update(cx, |panel, cx| panel.set_profile(changed, cx));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            panel
                .read_with(vcx, |panel, cx| panel.editor_text(cx))
                .is_none()
        );
        assert!(vcx.debug_bounds("mongo-editor").is_none());
        assert!(panel.read_with(vcx, |panel, _| panel.editor.is_none()));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.save_editor(window, cx));
        });
        vcx.run_until_parked();
        assert!(calls.replaces.lock().unwrap().is_empty());
    }

    #[gpui_kit::test]
    fn edit_refetches_the_full_canonical_document_by_id(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Dev, false),
            CollectionType::Collection,
        );
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.projection_input.update(cx, |input, cx| {
                    input.set_value(r#"{"name":1}"#, window, cx);
                });
            });
        });
        vcx.run_until_parked();
        run_find(vcx, &panel);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.documents[0].canonical.clone()),
            PROJECTED_CANONICAL
        );

        select_row(vcx, &panel, 0);
        click_id(vcx, "mongo-edit");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.editor_valid() == Some(true))
        });
        let finds = calls.finds.lock().unwrap();
        assert_eq!(finds.len(), 2);
        assert_eq!(
            finds[1].filter.as_deref(),
            Some(r#"{"_id":{"$eq":{"$oid":"64b000000000000000000001"}}}"#)
        );
        assert!(finds[1].projection.is_none());
        assert_eq!(finds[1].limit, 1);
        drop(finds);
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.editor_text(cx).unwrap()),
            FULL_CANONICAL,
            "edit must use the canonical refetch, not the projected row"
        );
    }

    #[gpui_kit::test]
    fn restored_aggregate_tab_does_not_auto_run(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_restored_panel(
            cx,
            profile(Environment::Dev, false),
            false,
            MongoTabMode::Aggregate,
            r#"[{"$match":{"name":"Ayla"}}]"#,
        );
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_active(true, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                panel.session_status(cx) == ConnectionStatus::Ready
            })
        });
        vcx.run_until_parked();
        assert!(
            calls.aggregates.lock().unwrap().is_empty(),
            "a restored Aggregate tab must never auto-run"
        );
        assert!(calls.finds.lock().unwrap().is_empty());
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.mode()),
            MongoTabMode::Aggregate
        );
        assert!(matches!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            crate::session::SavedTab::Document {
                mode: MongoTabMode::Aggregate,
                ..
            }
        ));
    }

    #[gpui_kit::test]
    fn stopping_a_running_query_shows_the_stop_notice(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Dev, false),
            CollectionType::Collection,
        );
        calls.block.store(true, Ordering::SeqCst);
        set_filter(vcx, &panel, r#"{"slow":true}"#);
        click_id(vcx, "mongo-run");
        settle(vcx, |vcx| panel.read_with(vcx, |panel, _| panel.running));
        click_id(vcx, "mongo-stop");
        vcx.run_until_parked();
        assert!(!panel.read_with(vcx, |panel, _| panel.running));
        let status = panel
            .read_with(vcx, |panel, _| panel.status.clone())
            .expect("stop notice");
        assert_eq!(status.text, STOPPED_NOTICE);

        // Write-pipeline stop names the risk that the server may still complete the write.
        click_id(vcx, "mongo-mode-aggregate");
        let pipeline = r#"[{"$match":{"slow":true}},{"$out":"archive"}]"#;
        set_pipeline(vcx, &panel, pipeline);
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                let target = panel.write_target("shop".to_string(), "orders".to_string());
                panel.confirm_write_pipeline(target, pipeline.to_string(), 0, window, cx);
            });
        });
        vcx.run_until_parked();
        assert!(panel.read_with(vcx, |panel, _| panel.running));
        click_id(vcx, "mongo-stop");
        vcx.run_until_parked();
        assert_eq!(
            panel
                .read_with(vcx, |panel, _| panel.status.clone())
                .expect("stop notice")
                .text,
            STOPPED_WRITE_NOTICE
        );
    }

    #[gpui_kit::test]
    fn page_size_and_pagination_request_expected_windows(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Dev, false),
            CollectionType::Collection,
        );
        run_find(vcx, &panel);
        {
            let finds = calls.finds.lock().unwrap();
            assert_eq!(finds.last().unwrap().limit, 50);
            assert_eq!(finds.last().unwrap().skip, 0);
        }
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("mongo-range").is_some(),
            "the pagination range renders after a query"
        );
        click_id(vcx, "mongo-next");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.result_loaded && !panel.running)
        });
        let finds = calls.finds.lock().unwrap();
        assert_eq!(finds.last().unwrap().limit, 50);
        assert_eq!(finds.last().unwrap().skip, 50);
    }

    #[gpui_kit::test]
    fn changing_page_size_restarts_from_first_page(cx: &mut TestAppContext) {
        let (panel, calls, vcx) = build_panel(
            cx,
            profile(Environment::Dev, false),
            CollectionType::Collection,
        );
        run_find(vcx, &panel);
        click_id(vcx, "mongo-next");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.result_loaded && !panel.running)
        });
        assert_eq!(panel.read_with(vcx, |panel, _| panel.page), 1);

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_page_size(25, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.result_loaded && !panel.running && panel.page_size == 25 && panel.page == 0
            })
        });
        let finds = calls.finds.lock().unwrap();
        assert_eq!(finds.last().unwrap().limit, 25);
        assert_eq!(finds.last().unwrap().skip, 0);
    }
}
