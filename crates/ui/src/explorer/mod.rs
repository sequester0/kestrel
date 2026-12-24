//! Unified, DataGrip-style object explorer.
//!
//! The explorer owns the connection tree: profiles grouped by environment, the lazily loaded
//! database/schema/relation hierarchy of every session, and the columns of each relation. It
//! paints a virtualised flat list and turns row interactions into [`ExplorerEvent`]s, so the
//! workspace can open consoles or dialogs without the explorer knowing about panels.

mod model;
mod row;

pub use model::{
    ExplorerGrouping, ExplorerRow, NodeId, NodeKind, RESOURCE_CHILD_KINDS, RevealTarget,
    StatusTone, TableGroupKind, build_visible_rows, build_visible_rows_with_grouping,
    default_database, default_namespace, is_resource_connection, is_view, reveal_target,
    status_level_tone, visible_databases,
};

use std::collections::{HashMap, HashSet};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AdminObject, AdminObjectKind, ConnectionProfile, DiagramScope, Environment, LogTarget,
    PrincipalInfo, ResourceKind, ResourceRef, ResourceSummary, RoutineRef, ServiceKind, TableId,
    TableRef, quote_ident,
};
use uuid::Uuid;

use crate::NewQueryConsole;
use crate::connections::{
    Catalog, CatalogScope, ConnectionEvent, ConnectionManager, ConnectionStatus, Loadable, TableKey,
};
use crate::icons::Lucide;
use crate::service_menu;
use crate::state::{AppServices, ProfilesModel};
use crate::workspace_view::NewConnection;

/// Events raised by [`ObjectExplorer`]; the workspace owns consoles and dialogs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExplorerEvent {
    /// A connection or a descendant of it was selected.
    Selected(Uuid),
    /// Open or focus the SQL console of a connection, switching it to `database` when given.
    OpenConsole {
        /// Connection the console belongs to.
        connection_id: Uuid,
        /// Database the console should run on; `None` keeps the profile's default.
        database: Option<String>,
    },
    /// Open a new SQL console for a connection, optionally on `database`.
    NewConsole {
        /// Connection the new console belongs to.
        connection_id: Uuid,
        /// Database the new console starts on; `None` keeps the profile's default.
        database: Option<String>,
    },
    /// Open the New Connection dialog pre-selected to a service kind.
    NewDataSource(ServiceKind),
    /// Open the Import from DBeaver dialog.
    ImportFromDbeaver,
    /// Open the Import from DataGrip dialog.
    ImportFromDataGrip,
    /// Open the console of a connection, switch it to `database` and preview a relation.
    OpenTable {
        /// Connection the relation belongs to.
        connection_id: Uuid,
        /// Database the relation lives in.
        database: Option<String>,
        /// Relation to preview.
        table: TableRef,
    },
    /// Open or focus an interactive ER diagram for a database, schema or table scope.
    ShowDiagram {
        /// Connection the diagram belongs to.
        connection_id: Uuid,
        /// Database the diagram covers; `None` uses the connection's default database.
        database: Option<String>,
        /// Portion of the database to diagram.
        scope: DiagramScope,
    },
    /// Insert an identifier into the active console of a connection.
    InsertText {
        /// Connection whose console receives the text.
        connection_id: Uuid,
        /// Text to insert.
        text: String,
    },
    /// Open the edit dialog of a connection.
    Edit(Uuid),
    /// Open the visible-databases picker of a connection.
    ConfigureDatabases(Uuid),
    /// Open the delete confirmation of a connection.
    Delete(Uuid),
    /// Open or focus the live log panel of a resource.
    OpenLogs {
        /// Connection the stream belongs to.
        connection_id: Uuid,
        /// Stream target (pod, deployment, …).
        target: LogTarget,
        /// Title shown in the dock tab.
        title: String,
    },
    /// Open a new SQL console showing the definition of a routine.
    ShowRoutineDefinition {
        /// Connection the routine belongs to.
        connection_id: Uuid,
        /// Database the routine lives in; `None` uses the profile's default.
        database: Option<String>,
        /// Routine whose DDL should be loaded.
        routine: RoutineRef,
    },
    /// Open or focus the YAML / Describe viewer of a resource.
    InspectResource {
        /// Connection the resource belongs to.
        connection_id: Uuid,
        /// Resource to inspect.
        reference: ResourceRef,
    },
    /// Open an interactive Kubernetes terminal scoped to a namespace.
    OpenTerminal {
        /// Connection the terminal belongs to.
        connection_id: Uuid,
        /// Optional namespace override.
        namespace: Option<String>,
        /// Whether to launch the external terminal instead of the embedded tab.
        external: bool,
    },
    /// Open the actor editor for a role, or the New Role dialog when `role` is `None`.
    OpenRole {
        /// Connection the role belongs to.
        connection_id: Uuid,
        /// Role to open; `None` opens the New Role dialog.
        role: Option<String>,
    },
    /// Inspect one server or database principal.
    InspectPrincipal {
        /// Connection the principal belongs to.
        connection_id: Uuid,
        /// Database the principal belongs to; `None` for server principals.
        database: Option<String>,
        /// Kind of principal list the principal came from.
        kind: AdminObjectKind,
        /// Principal to inspect.
        principal: PrincipalInfo,
    },
}

/// A reveal request waiting for the catalog of one connection to load.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingReveal {
    connection_id: Uuid,
    expand_default_tables: bool,
}

/// Tables multi-selected in one explorer tree for a scoped ER diagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMultiSelection {
    /// Connection the selected tables belong to.
    pub connection_id: Uuid,
    /// Database the selected tables live in.
    pub database: String,
    /// Selected relation rows mapped to their diagram table ids.
    pub tables: HashMap<NodeId, TableId>,
}

/// Whether a visible row should be highlighted as selected.
///
/// While a non-empty table multi-selection is active, its table set alone decides the highlight:
/// the focused row may have just been toggled off with Ctrl+click and must not stay highlighted.
fn is_row_highlighted(
    selected: Option<&NodeId>,
    multi: Option<&TableMultiSelection>,
    row_id: &NodeId,
) -> bool {
    match multi {
        Some(multi) if !multi.tables.is_empty() => multi.tables.contains_key(row_id),
        _ => selected == Some(row_id),
    }
}

/// The unified connection and object tree.
///
/// Profiles come from [`ProfilesModel`] and every session (status plus lazily loaded catalog)
/// from [`ConnectionManager`]. Expansion, the filter and the selection live here; the rows are
/// recomputed from them, so a catalog refresh never loses the expanded state.
pub struct ObjectExplorer {
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    expanded: HashSet<NodeId>,
    collapsed_envs: HashSet<Environment>,
    collapsed_kind_groups: HashSet<NodeId>,
    /// Nodes the user collapsed while the filter is active; cleared whenever the filter changes.
    filter_collapsed: HashSet<NodeId>,
    grouping: ExplorerGrouping,
    selected: Option<NodeId>,
    /// Tables multi-selected with Ctrl/Shift-click, if any.
    multi: Option<TableMultiSelection>,
    /// Anchor row for Shift-click range selection.
    anchor: Option<NodeId>,
    filter_input: Entity<InputState>,
    /// Whether the trimmed filter was empty at the last change event.
    filter_was_empty: bool,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    pending_reveal: Option<PendingReveal>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ExplorerEvent> for ObjectExplorer {}

impl ObjectExplorer {
    /// Creates an explorer bound to `profiles` and `connections`.
    pub fn new(
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter…")
                .clean_on_escape()
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &filter_input,
            window,
            |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.filter_collapsed.clear();
                    let filter_empty = this.filter_input.read(cx).value().trim().is_empty();
                    let became_empty = filter_empty && !this.filter_was_empty;
                    this.filter_was_empty = filter_empty;
                    if became_empty {
                        let connected: Vec<Uuid> = this
                            .profiles
                            .read(cx)
                            .profiles
                            .iter()
                            .map(|profile| profile.id)
                            .filter(|id| this.connections.read(cx).is_connected(*id))
                            .collect();
                        for id in connected {
                            this.reload_expanded_nodes(id, cx);
                        }
                    }
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, _, cx| this.on_connection_event(event, cx),
        ));
        subscriptions.push(cx.observe(&profiles, |this, _, cx| this.on_profiles_changed(cx)));

        Self {
            profiles,
            connections,
            expanded: HashSet::new(),
            collapsed_envs: HashSet::new(),
            collapsed_kind_groups: HashSet::new(),
            filter_collapsed: HashSet::new(),
            grouping: crate::theme::load_explorer_grouping(),
            selected: None,
            multi: None,
            anchor: None,
            filter_input,
            filter_was_empty: true,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            pending_reveal: None,
            _subscriptions: subscriptions,
        }
    }

    /// Rows that are visible for the current expansion and filter state.
    pub fn visible_rows(&self, cx: &App) -> Vec<ExplorerRow> {
        let profiles = self.profiles.read(cx).profiles.clone();
        let filter = self.filter_input.read(cx).value().to_string();
        let manager = self.connections.read(cx);
        build_visible_rows_with_grouping(
            &profiles,
            |id| (manager.status(id), manager.catalog(id)),
            |id, database| manager.database_status(id, database),
            |id| manager.has_live_session(id),
            &self.expanded,
            &self.collapsed_envs,
            &self.collapsed_kind_groups,
            &self.filter_collapsed,
            &filter,
            self.grouping,
        )
    }

    /// Connection and optional database of the selected visible row when a new SQL console can
    /// be opened on it.
    ///
    /// Returns `None` for non-SQL connections and for SQL kinds whose provider is not registered.
    pub fn console_target(&self, cx: &App) -> Option<(Uuid, Option<String>)> {
        let selected = self.selected.as_ref()?;
        let rows = self.visible_rows(cx);
        let row = rows.iter().find(|row| &row.id == selected)?;
        let connection_id = row.kind.connection_id()?;
        let database = row.kind.database().map(str::to_string);
        let kind = self
            .profiles
            .read(cx)
            .profile(connection_id)
            .map(|profile| profile.kind)?;
        if !matches!(kind, ServiceKind::Postgres | ServiceKind::Mssql) {
            return None;
        }
        AppServices::global(cx)
            .providers
            .supports(kind)
            .then_some((connection_id, database))
    }

    /// Expands a connection and connects it, optionally revealing its first table.
    ///
    /// `expand_default_tables` is used by `KESTREL_DEMO=1`: once the database and table lists
    /// have loaded, the default database, its `public` (or first) schema and the `Tables` folder
    /// are expanded and the first table is selected.
    pub fn reveal_connection(
        &mut self,
        id: Uuid,
        expand_default_tables: bool,
        cx: &mut Context<Self>,
    ) {
        self.expanded.insert(NodeId::connection(id));
        self.selected = Some(NodeId::connection(id));
        self.pending_reveal = Some(PendingReveal {
            connection_id: id,
            expand_default_tables,
        });

        self.connections
            .update(cx, |manager, cx| manager.ensure_connected(id, cx));
        if self.connections.read(cx).is_connected(id) {
            self.ensure_connection_catalog(id, cx);
            self.advance_reveal(id, cx);
        }
        cx.notify();
    }

    fn on_connection_event(&mut self, event: &ConnectionEvent, cx: &mut Context<Self>) {
        match event {
            ConnectionEvent::StateChanged(id) => {
                let id = *id;
                match self.connections.read(cx).status(id) {
                    ConnectionStatus::Ready => {
                        self.ensure_connection_catalog(id, cx);
                        self.reload_expanded_nodes(id, cx);
                    }
                    ConnectionStatus::Failed(_) => {
                        // The catalog a reveal waits for will never arrive, so drop the request
                        // instead of expanding on a much later reconnect.
                        if self
                            .pending_reveal
                            .as_ref()
                            .is_some_and(|pending| pending.connection_id == id)
                        {
                            self.pending_reveal = None;
                        }
                    }
                    ConnectionStatus::Idle | ConnectionStatus::Connecting => {}
                }
                self.advance_reveal(id, cx);
            }
            ConnectionEvent::CatalogChanged(id, scope) => {
                let id = *id;
                if matches!(scope, CatalogScope::Databases) {
                    self.ensure_default_tables(id, cx);
                }
                self.reload_expanded_nodes(id, cx);
                self.advance_reveal(id, cx);
            }
        }
        cx.notify();
    }

    fn on_profiles_changed(&mut self, cx: &mut Context<Self>) {
        let known: HashSet<Uuid> = self
            .profiles
            .read(cx)
            .profiles
            .iter()
            .map(|profile| profile.id)
            .collect();
        self.expanded
            .retain(|id| id.connection_id().is_none_or(|id| known.contains(&id)));
        self.filter_collapsed
            .retain(|id| id.connection_id().is_none_or(|id| known.contains(&id)));
        self.selected = self
            .selected
            .take()
            .filter(|id| id.connection_id().is_none_or(|id| known.contains(&id)));
        if self
            .multi
            .as_ref()
            .is_some_and(|multi| !known.contains(&multi.connection_id))
        {
            self.multi = None;
        }
        if self.anchor.as_ref().is_some_and(|anchor| {
            anchor
                .connection_id()
                .is_some_and(|id| !known.contains(&id))
        }) {
            self.anchor = None;
        }
        if self
            .pending_reveal
            .as_ref()
            .is_some_and(|pending| !known.contains(&pending.connection_id))
        {
            self.pending_reveal = None;
        }
        // A database hidden by a visibility change no longer exists in the tree; keep the
        // selection on its parent Databases folder instead of a row that cannot be rendered.
        let hidden_database = self
            .selected
            .as_ref()
            .and_then(NodeId::database_target)
            .map(|(connection_id, database)| (connection_id, database.to_string()));
        if let Some((connection_id, database)) = hidden_database {
            let is_visible = {
                let profile = self.profiles.read(cx).profile(connection_id).cloned();
                profile.and_then(|profile| {
                    let manager = self.connections.read(cx);
                    let names = manager
                        .catalog(connection_id)
                        .and_then(|catalog| catalog.databases().data())?;
                    let default = default_database(&profile, names);
                    Some(
                        visible_databases(&profile, names, default)
                            .iter()
                            .any(|name| name.as_str() == database),
                    )
                })
            };
            if is_visible == Some(false) {
                self.selected = Some(NodeId::databases(connection_id));
            }
        }
        cx.notify();
    }

    /// Loads the databases of a ready connection and the tables of its default database.
    fn ensure_connection_catalog(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if !self.expanded.contains(&NodeId::connection(id)) {
            return;
        }
        let Some(profile) = self.profiles.read(cx).profile(id).cloned() else {
            return;
        };
        // Cluster providers expose namespaces instead of SQL databases; loading the database list
        // of a Kubernetes profile would only fail and leave a misleading empty folder.
        if profile.kind == ServiceKind::Kubernetes || self.connections.read(cx).has_resources(id) {
            self.connections
                .update(cx, |manager, cx| manager.load_resource_roots(id, cx));
            return;
        }
        let default = self.loaded_default_database(id, &profile, cx);

        self.connections.update(cx, |manager, cx| {
            manager.load_databases(id, cx);
            if let Some(database) = default {
                manager.load_tables(id, Some(database), None, cx);
            }
        });
    }

    /// Loads the table list of the default database once the database list is known.
    fn ensure_default_tables(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let relevant = self.expanded.contains(&NodeId::connection(id))
            || self.expanded.contains(&NodeId::databases(id))
            || self
                .pending_reveal
                .as_ref()
                .is_some_and(|pending| pending.connection_id == id);
        if !relevant {
            return;
        }
        let Some(profile) = self.profiles.read(cx).profile(id).cloned() else {
            return;
        };
        let Some(database) = self.loaded_default_database(id, &profile, cx) else {
            return;
        };
        self.connections.update(cx, |manager, cx| {
            manager.load_tables(id, Some(database), None, cx);
        });
    }

    /// Requests the data of expanded nodes below `id` that lost their catalog entry.
    ///
    /// A reconnect or a catalog refresh clears the loaded data while the expansion state is kept,
    /// so an expanded folder would otherwise render open-and-empty until it was collapsed and
    /// reopened. Only entries that were never loaded are requested; a failed entry keeps its
    /// inline error and its explicit retry, and an expanded database only loads once its own
    /// session is ready.
    fn reload_expanded_nodes(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let rows = self.visible_rows(cx);
        let stale: Vec<ExplorerRow> = {
            let manager = self.connections.read(cx);
            let Some(catalog) = manager.catalog(id) else {
                return;
            };
            rows.iter()
                .filter(|row| row.expanded && row.kind.connection_id() == Some(id))
                .filter(|row| {
                    needs_reload(&row.kind, catalog, |database| {
                        manager.database_status(id, database)
                    })
                })
                .cloned()
                .collect()
        };

        for row in stale {
            self.load_for(&row, cx);
        }
    }

    /// The default database of `id` once the database list has loaded.
    fn loaded_default_database(
        &self,
        id: Uuid,
        profile: &ConnectionProfile,
        cx: &App,
    ) -> Option<String> {
        let databases = self
            .connections
            .read(cx)
            .catalog(id)
            .and_then(|catalog| catalog.databases().data())
            .cloned()?;
        default_database(profile, &databases).map(str::to_string)
    }

    /// Applies a pending reveal as soon as its catalog data is available.
    fn advance_reveal(&mut self, id: Uuid, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_reveal.clone() else {
            return;
        };
        if pending.connection_id != id {
            return;
        }
        if !pending.expand_default_tables {
            self.pending_reveal = None;
            return;
        }
        let Some(profile) = self.profiles.read(cx).profile(id).cloned() else {
            return;
        };

        if profile.kind == ServiceKind::Kubernetes || self.connections.read(cx).has_resources(id) {
            self.advance_cluster_reveal(id, &profile, cx);
            self.reload_expanded_nodes(id, cx);
            return;
        }

        let target = {
            let manager = self.connections.read(cx);
            if manager.status(id) != ConnectionStatus::Ready {
                return;
            }
            let Some(catalog) = manager.catalog(id) else {
                return;
            };
            let Some(databases) = catalog.databases().data() else {
                return;
            };
            let Some(default) = default_database(&profile, databases).map(str::to_string) else {
                return;
            };
            let Some(Loadable::Loaded(tables, _)) = catalog.tables(Some(&default), None) else {
                return;
            };
            reveal_target(id, &profile, databases, tables)
        };

        let Some(target) = target else {
            return;
        };
        self.expanded.extend(target.expanded);
        if let Some(selected) = target.selected {
            self.selected = Some(selected);
        }
        self.pending_reveal = None;
        self.reload_expanded_nodes(id, cx);
        cx.notify();
    }

    /// Expands the default namespace and its `Pods`/`Deployments`/`Services` folders.
    fn advance_cluster_reveal(
        &mut self,
        id: Uuid,
        profile: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        let namespace = {
            let manager = self.connections.read(cx);
            if manager.status(id) != ConnectionStatus::Ready {
                return;
            }
            let Some(catalog) = manager.catalog(id) else {
                return;
            };
            let Some(namespaces) = catalog.resource_roots().data() else {
                return;
            };
            let default = default_namespace(profile);
            let chosen = namespaces
                .iter()
                .find(|namespace| default == Some(namespace.reference.name.as_str()))
                .or_else(|| {
                    namespaces
                        .iter()
                        .find(|namespace| namespace.reference.name == "default")
                })
                .or_else(|| namespaces.first());
            chosen.map(|namespace| namespace.reference.name.clone())
        };
        let Some(namespace) = namespace else {
            self.pending_reveal = None;
            return;
        };

        self.expanded.insert(NodeId::connection(id));
        self.expanded.insert(NodeId::namespaces(id));
        self.expanded.insert(NodeId::namespace(id, &namespace));
        for kind in RESOURCE_CHILD_KINDS {
            self.expanded
                .insert(NodeId::resource_folder(id, &namespace, &kind));
        }
        self.selected = Some(NodeId::namespace(id, &namespace));
        self.pending_reveal = None;

        self.connections.update(cx, move |manager, cx| {
            for kind in RESOURCE_CHILD_KINDS {
                manager.load_resources(id, namespace.clone(), kind, cx);
            }
        });
        cx.notify();
    }

    fn focus_explorer(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    fn select_row(&mut self, row: &ExplorerRow, cx: &mut Context<Self>) {
        self.multi = None;
        self.selected = Some(row.id.clone());
        self.anchor = Some(row.id.clone());
        if let Some(connection_id) = row.kind.connection_id() {
            cx.emit(ExplorerEvent::Selected(connection_id));
        }
    }

    fn toggle_relation_multi(
        &mut self,
        row: &ExplorerRow,
        connection_id: Uuid,
        database: &str,
        table_id: TableId,
        cx: &mut Context<Self>,
    ) {
        let same_context = self.multi.as_ref().is_some_and(|multi| {
            multi.connection_id == connection_id && multi.database == database
        });
        if !same_context {
            let mut tables = HashMap::new();
            if self.multi.is_none()
                && let Some(selected) = self.selected.clone()
            {
                let rows = self.visible_rows(cx);
                if let Some((selected_connection, selected_database, selected_table)) = rows
                    .iter()
                    .find(|candidate| candidate.id == selected)
                    .and_then(relation_multi_target)
                    && selected_connection == connection_id
                    && selected_database == database
                {
                    tables.insert(selected, selected_table);
                }
            }
            self.multi = Some(TableMultiSelection {
                connection_id,
                database: database.to_string(),
                tables,
            });
        }
        if let Some(multi) = self.multi.as_mut()
            && multi.tables.remove(&row.id).is_none()
        {
            multi.tables.insert(row.id.clone(), table_id);
        }
        self.selected = Some(row.id.clone());
        self.anchor = Some(row.id.clone());
        if let Some(connection_id) = row.kind.connection_id() {
            cx.emit(ExplorerEvent::Selected(connection_id));
        }
    }

    fn select_relation_range(
        &mut self,
        row: &ExplorerRow,
        connection_id: Uuid,
        database: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let rows = self.visible_rows(cx);
        let Some(clicked_index) = rows.iter().position(|candidate| candidate.id == row.id) else {
            return false;
        };
        let Some(anchor) = self.anchor.as_ref() else {
            return false;
        };
        let Some(anchor_index) = rows.iter().position(|candidate| &candidate.id == anchor) else {
            return false;
        };
        let Some((anchor_connection, anchor_database, _)) =
            relation_multi_target(&rows[anchor_index])
        else {
            return false;
        };
        if anchor_connection != connection_id || anchor_database != database {
            return false;
        }
        let (start, end) = if anchor_index <= clicked_index {
            (anchor_index, clicked_index)
        } else {
            (clicked_index, anchor_index)
        };
        let mut tables = HashMap::new();
        for candidate in &rows[start..=end] {
            if let Some((candidate_connection, candidate_database, table_id)) =
                relation_multi_target(candidate)
                && candidate_connection == connection_id
                && candidate_database == database
            {
                tables.insert(candidate.id.clone(), table_id);
            }
        }
        if tables.is_empty() {
            return false;
        }
        self.multi = Some(TableMultiSelection {
            connection_id,
            database: database.to_string(),
            tables,
        });
        self.selected = Some(row.id.clone());
        if let Some(connection_id) = row.kind.connection_id() {
            cx.emit(ExplorerEvent::Selected(connection_id));
        }
        true
    }

    fn toggle_row(&mut self, row: &ExplorerRow, window: &mut Window, cx: &mut Context<Self>) {
        let filter_active = !self.filter_input.read(cx).value().trim().is_empty();
        match &row.kind {
            NodeKind::EnvGroup { environment, .. } => {
                if filter_active {
                    if row.expanded {
                        self.filter_collapsed.insert(row.id.clone());
                        self.collapsed_envs.insert(*environment);
                    } else {
                        self.filter_collapsed.remove(&row.id);
                        self.collapsed_envs.remove(environment);
                    }
                } else if !self.collapsed_envs.remove(environment) {
                    self.collapsed_envs.insert(*environment);
                }
            }
            NodeKind::KindGroup { .. } => {
                if filter_active {
                    if row.expanded {
                        self.filter_collapsed.insert(row.id.clone());
                        self.collapsed_kind_groups.insert(row.id.clone());
                    } else {
                        self.filter_collapsed.remove(&row.id);
                        self.collapsed_kind_groups.remove(&row.id);
                    }
                } else if !self.collapsed_kind_groups.remove(&row.id) {
                    self.collapsed_kind_groups.insert(row.id.clone());
                }
            }
            _ if row.expandable => {
                if row.expanded {
                    if filter_active {
                        self.filter_collapsed.insert(row.id.clone());
                    }
                    self.expanded.remove(&row.id);
                } else {
                    self.filter_collapsed.remove(&row.id);
                    self.expanded.insert(row.id.clone());
                    self.load_for(row, cx);
                    if let Some(id) = row.kind.connection_id() {
                        self.reload_expanded_nodes(id, cx);
                    }
                }
            }
            _ => return,
        }
        self.focus_explorer(window, cx);
        cx.notify();
    }

    fn expand_row(&mut self, row: &ExplorerRow, cx: &mut Context<Self>) {
        match &row.kind {
            NodeKind::EnvGroup { environment, .. } => {
                self.filter_collapsed.remove(&row.id);
                self.collapsed_envs.remove(environment);
            }
            NodeKind::KindGroup { .. } => {
                self.filter_collapsed.remove(&row.id);
                self.collapsed_kind_groups.remove(&row.id);
            }
            _ if row.expandable => {
                self.filter_collapsed.remove(&row.id);
                if self.expanded.insert(row.id.clone()) {
                    self.load_for(row, cx);
                    if let Some(id) = row.kind.connection_id() {
                        self.reload_expanded_nodes(id, cx);
                    }
                }
            }
            _ => return,
        }
        cx.notify();
    }

    fn collapse_row(&mut self, row: &ExplorerRow, cx: &mut Context<Self>) {
        let filter_active = !self.filter_input.read(cx).value().trim().is_empty();
        match &row.kind {
            NodeKind::EnvGroup { environment, .. } => {
                if filter_active && row.expanded {
                    self.filter_collapsed.insert(row.id.clone());
                }
                self.collapsed_envs.insert(*environment);
            }
            NodeKind::KindGroup { .. } => {
                if filter_active && row.expanded {
                    self.filter_collapsed.insert(row.id.clone());
                }
                self.collapsed_kind_groups.insert(row.id.clone());
            }
            _ => {
                if filter_active && row.expanded {
                    self.filter_collapsed.insert(row.id.clone());
                }
                self.expanded.remove(&row.id);
            }
        }
        cx.notify();
    }

    /// Requests the data a newly expanded row needs.
    fn load_for(&mut self, row: &ExplorerRow, cx: &mut Context<Self>) {
        match &row.kind {
            NodeKind::Connection { profile, .. } => {
                let id = profile.id;
                self.connections
                    .update(cx, |manager, cx| manager.ensure_connected(id, cx));
                // An already-ready session emits nothing on `ensure_connected`, so load the
                // catalog here as well; expanding a connection after a reconnect must not open
                // onto an empty tree.
                self.ensure_connection_catalog(id, cx);
            }
            NodeKind::DatabasesFolder { connection_id, .. } => {
                let id = *connection_id;
                self.connections
                    .update(cx, |manager, cx| manager.load_databases(id, cx));
                self.ensure_default_tables(id, cx);
            }
            NodeKind::Database {
                connection_id,
                name,
                ..
            } => {
                let id = *connection_id;
                let database = name.clone();
                let document = row.document
                    || self
                        .profiles
                        .read(cx)
                        .profile(id)
                        .is_some_and(|profile| profile.kind == ServiceKind::MongoDb)
                    || self
                        .connections
                        .read(cx)
                        .catalog(id)
                        .is_some_and(|catalog| catalog.supports_documents);
                self.connections.update(cx, |manager, cx| {
                    manager.ensure_database_connected(id, database.clone(), cx);
                    manager.load_tables(id, Some(database.clone()), None, cx);
                    let tables_loaded = manager
                        .catalog(id)
                        .and_then(|catalog| catalog.tables(Some(&database), None))
                        .is_some_and(Loadable::is_loaded);
                    if tables_loaded && !document {
                        manager.load_routines(id, Some(database.clone()), cx);
                        manager.load_sequences(id, Some(database), cx);
                    }
                });
            }
            NodeKind::Schema {
                connection_id,
                database,
                ..
            }
            | NodeKind::TablesFolder {
                connection_id,
                database,
                ..
            }
            | NodeKind::ViewsFolder {
                connection_id,
                database,
                ..
            } => {
                let id = *connection_id;
                let database = database.clone();
                self.connections.update(cx, |manager, cx| {
                    manager.load_tables(id, Some(database), None, cx);
                });
            }
            NodeKind::RoutinesFolder {
                connection_id,
                database,
                ..
            } => {
                let id = *connection_id;
                let database = database.clone();
                self.connections.update(cx, |manager, cx| {
                    manager.load_routines(id, Some(database), cx);
                });
            }
            NodeKind::SequencesFolder {
                connection_id,
                database,
                ..
            } => {
                let id = *connection_id;
                let database = database.clone();
                self.connections.update(cx, |manager, cx| {
                    manager.load_sequences(id, Some(database), cx);
                });
            }
            NodeKind::Relation {
                connection_id,
                database,
                table,
                ..
            }
            | NodeKind::ColumnsFolder {
                connection_id,
                database,
                table,
                ..
            }
            | NodeKind::TableGroup {
                connection_id,
                database,
                table,
                ..
            } => {
                let id = *connection_id;
                let database = database.clone();
                let table = table.clone();
                self.connections.update(cx, |manager, cx| {
                    manager.load_details(id, Some(database), table, cx);
                });
            }
            NodeKind::ServerObjectsFolder { connection_id, .. } => {
                let id = *connection_id;
                let kinds: Vec<AdminObjectKind> = self
                    .connections
                    .read(cx)
                    .catalog(id)
                    .map(|catalog| {
                        catalog
                            .admin_kinds
                            .iter()
                            .copied()
                            .filter(|kind| !kind.is_database_scoped())
                            .collect()
                    })
                    .unwrap_or_default();
                self.connections.update(cx, move |manager, cx| {
                    for kind in kinds {
                        manager.load_admin_objects(id, None, kind, cx);
                    }
                });
            }
            NodeKind::AdminFolder {
                connection_id,
                database,
                kind,
                ..
            } => {
                let id = *connection_id;
                let database = database.clone();
                let kind = *kind;
                self.connections.update(cx, move |manager, cx| {
                    manager.load_admin_objects(id, database, kind, cx);
                });
            }
            NodeKind::NamespacesFolder { connection_id, .. } => {
                let id = *connection_id;
                self.connections
                    .update(cx, |manager, cx| manager.load_resource_roots(id, cx));
            }
            NodeKind::Namespace {
                connection_id,
                name,
                ..
            } => {
                let id = *connection_id;
                let namespace = name.clone();
                self.connections.update(cx, move |manager, cx| {
                    for kind in RESOURCE_CHILD_KINDS {
                        manager.load_resources(id, namespace.clone(), kind, cx);
                    }
                });
            }
            NodeKind::ResourceFolder {
                connection_id,
                namespace,
                kind,
                ..
            } => {
                let id = *connection_id;
                let namespace = namespace.clone();
                let kind = kind.clone();
                self.connections.update(cx, move |manager, cx| {
                    manager.load_resources(id, namespace, kind, cx);
                });
            }
            _ => {}
        }
    }

    fn on_row_click(
        &mut self,
        row: ExplorerRow,
        click_count: usize,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_explorer(window, cx);
        let double_click = click_count >= 2;

        match &row.kind {
            NodeKind::EnvGroup { .. } => {
                self.select_row(&row, cx);
                if !double_click {
                    self.toggle_row(&row, window, cx);
                }
            }
            NodeKind::KindGroup { .. } => {
                self.select_row(&row, cx);
                if !double_click {
                    self.toggle_row(&row, window, cx);
                }
            }
            NodeKind::Connection { profile, .. } => {
                self.select_row(&row, cx);
                if double_click && !row.document {
                    cx.emit(ExplorerEvent::OpenConsole {
                        connection_id: profile.id,
                        database: None,
                    });
                } else {
                    self.toggle_row(&row, window, cx);
                }
            }
            NodeKind::Database {
                connection_id,
                name,
                ..
            } => {
                self.select_row(&row, cx);
                if double_click && !row.document {
                    // Double-clicking a database opens a console on it, exactly like selecting
                    // the database in DataGrip or SSMS.
                    cx.emit(ExplorerEvent::OpenConsole {
                        connection_id: *connection_id,
                        database: Some(name.clone()),
                    });
                } else {
                    // MongoDB databases are not SQL consoles: a double-click only toggles the
                    // database node.
                    self.toggle_row(&row, window, cx);
                }
            }
            NodeKind::Relation {
                connection_id,
                database,
                table,
                is_view,
            } => {
                if !row.document && !*is_view && modifiers.secondary(cx) {
                    let table_id = TableId {
                        schema: table.schema.clone().unwrap_or_default(),
                        name: table.name.clone(),
                    };
                    self.toggle_relation_multi(&row, *connection_id, database, table_id, cx);
                } else if !row.document
                    && !*is_view
                    && modifiers.shift
                    && self.select_relation_range(&row, *connection_id, database, cx)
                {
                    // Shift-click range selection completed.
                } else {
                    self.select_row(&row, cx);
                    if double_click {
                        cx.emit(ExplorerEvent::OpenTable {
                            connection_id: *connection_id,
                            database: Some(database.clone()),
                            table: table.clone(),
                        });
                    }
                }
            }
            NodeKind::Routine {
                connection_id,
                database,
                routine,
            } => {
                self.select_row(&row, cx);
                if click_count == 2 && !row.document {
                    cx.emit(ExplorerEvent::ShowRoutineDefinition {
                        connection_id: *connection_id,
                        database: Some(database.clone()),
                        routine: routine.clone(),
                    });
                }
            }
            NodeKind::Sequence { .. }
            | NodeKind::Index { .. }
            | NodeKind::ForeignKey { .. }
            | NodeKind::Trigger { .. } => {
                self.select_row(&row, cx);
            }
            NodeKind::Column {
                connection_id,
                name,
                ..
            } => {
                self.select_row(&row, cx);
                if double_click && !row.document {
                    cx.emit(ExplorerEvent::InsertText {
                        connection_id: *connection_id,
                        text: quote_ident(name),
                    });
                }
            }
            NodeKind::AdminObject {
                connection_id,
                database,
                kind,
                object,
            } => {
                self.select_row(&row, cx);
                if !row.document {
                    match object {
                        AdminObject::Role(role) if click_count == 2 => {
                            cx.emit(ExplorerEvent::OpenRole {
                                connection_id: *connection_id,
                                role: Some(role.name.clone()),
                            });
                        }
                        AdminObject::Principal(principal) if click_count == 2 => {
                            cx.emit(ExplorerEvent::InspectPrincipal {
                                connection_id: *connection_id,
                                database: database.clone(),
                                kind: *kind,
                                principal: principal.clone(),
                            });
                        }
                        _ => {}
                    }
                }
            }
            NodeKind::InlineError {
                connection_id,
                retry_scope,
                ..
            } => {
                self.select_row(&row, cx);
                let connection_id = *connection_id;
                let scope = retry_scope.clone();
                self.connections.update(cx, |manager, cx| {
                    manager.refresh(connection_id, scope, cx);
                });
            }
            NodeKind::Generic { leaf, .. } => {
                self.select_row(&row, cx);
                if !leaf {
                    self.toggle_row(&row, window, cx);
                }
            }
            NodeKind::Resource {
                connection_id,
                summary,
            } => {
                self.select_row(&row, cx);
                if double_click || row.id.is_root_resource() {
                    cx.emit(resource_action(*connection_id, summary));
                }
            }
            NodeKind::DatabasesFolder { .. }
            | NodeKind::Schema { .. }
            | NodeKind::TablesFolder { .. }
            | NodeKind::ViewsFolder { .. }
            | NodeKind::RoutinesFolder { .. }
            | NodeKind::SequencesFolder { .. }
            | NodeKind::ColumnsFolder { .. }
            | NodeKind::TableGroup { .. }
            | NodeKind::NamespacesFolder { .. }
            | NodeKind::Namespace { .. }
            | NodeKind::ResourceFolder { .. }
            | NodeKind::ServerObjectsFolder { .. }
            | NodeKind::AdminFolder { .. }
            | NodeKind::InlineLoading { .. } => {
                self.select_row(&row, cx);
                self.toggle_row(&row, window, cx);
            }
        }
        cx.notify();
    }

    fn selected_index(&self, rows: &[ExplorerRow]) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        rows.iter().position(|row| &row.id == selected)
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let rows = self.visible_rows(cx);
        if rows.is_empty() {
            return;
        }
        let index = match self.selected_index(&rows) {
            Some(index) => (index as isize + delta).clamp(0, rows.len() as isize - 1) as usize,
            None if delta >= 0 => 0,
            None => rows.len() - 1,
        };
        let row = rows[index].clone();
        self.select_row(&row, cx);
        self.scroll_handle
            .scroll_to_item(index, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn expand_selected(&mut self, cx: &mut Context<Self>) {
        let rows = self.visible_rows(cx);
        let Some(index) = self.selected_index(&rows) else {
            return;
        };
        let row = rows[index].clone();
        if !row.expandable {
            return;
        }
        if !row.expanded {
            self.expand_row(&row, cx);
            return;
        }
        let Some(child) = rows
            .get(index + 1)
            .filter(|child| child.depth == row.depth + 1)
            .cloned()
        else {
            return;
        };
        self.select_row(&child, cx);
        self.scroll_handle
            .scroll_to_item(index + 1, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn collapse_selected(&mut self, cx: &mut Context<Self>) {
        let rows = self.visible_rows(cx);
        let Some(index) = self.selected_index(&rows) else {
            return;
        };
        let row = rows[index].clone();
        if row.expandable && row.expanded {
            self.collapse_row(&row, cx);
            return;
        }
        // Walk up to the nearest row that is one level shallower: the parent of a schema is its
        // database, and the parent of a connection is its environment group, whose id is not a
        // prefix of the connection id.
        let parent = rows[..index]
            .iter()
            .rposition(|candidate| candidate.depth < row.depth);
        let Some(parent) = parent else {
            return;
        };
        let candidate = rows[parent].clone();
        self.select_row(&candidate, cx);
        self.scroll_handle
            .scroll_to_item(parent, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn activate_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.visible_rows(cx);
        let Some(index) = self.selected_index(&rows) else {
            return;
        };
        let row = rows[index].clone();
        match &row.kind {
            NodeKind::Connection { profile, .. } if !row.document => {
                cx.emit(ExplorerEvent::OpenConsole {
                    connection_id: profile.id,
                    database: None,
                });
            }
            NodeKind::Relation {
                connection_id,
                database,
                table,
                ..
            } => {
                cx.emit(ExplorerEvent::OpenTable {
                    connection_id: *connection_id,
                    database: Some(database.clone()),
                    table: table.clone(),
                });
            }
            NodeKind::Routine {
                connection_id,
                database,
                routine,
            } if !row.document => {
                cx.emit(ExplorerEvent::ShowRoutineDefinition {
                    connection_id: *connection_id,
                    database: Some(database.clone()),
                    routine: routine.clone(),
                });
            }
            NodeKind::Column {
                connection_id,
                name,
                ..
            } if !row.document => {
                cx.emit(ExplorerEvent::InsertText {
                    connection_id: *connection_id,
                    text: quote_ident(name),
                });
            }
            NodeKind::AdminObject {
                connection_id,
                database,
                kind,
                object,
            } if !row.document => match object {
                AdminObject::Role(role) => {
                    cx.emit(ExplorerEvent::OpenRole {
                        connection_id: *connection_id,
                        role: Some(role.name.clone()),
                    });
                }
                AdminObject::Principal(principal) => {
                    cx.emit(ExplorerEvent::InspectPrincipal {
                        connection_id: *connection_id,
                        database: database.clone(),
                        kind: *kind,
                        principal: principal.clone(),
                    });
                }
                AdminObject::Tablespace(_) | AdminObject::LinkedServer(_) => {}
            },
            NodeKind::InlineError {
                connection_id,
                retry_scope,
                ..
            } => {
                let connection_id = *connection_id;
                let scope = retry_scope.clone();
                self.connections.update(cx, |manager, cx| {
                    manager.refresh(connection_id, scope, cx);
                });
                cx.notify();
            }
            NodeKind::Resource {
                connection_id,
                summary,
            } => {
                cx.emit(resource_action(*connection_id, summary));
            }
            _ => self.toggle_row(&row, window, cx),
        }
    }

    fn handle_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match event.keystroke.key.as_str() {
            "up" => self.move_selection(-1, cx),
            "down" => self.move_selection(1, cx),
            "right" => self.expand_selected(cx),
            "left" => self.collapse_selected(cx),
            "enter" => self.activate_selected(window, cx),
            _ => return false,
        }
        true
    }

    fn render_header(&self, total: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let console_target = self.console_target(cx);
        let entity = cx.entity().downgrade();
        h_flex()
            .flex_shrink_0()
            .justify_between()
            .items_center()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.sidebar_border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().font_semibold().child("Explorer"))
                    .child(Tag::secondary().small().child(total.to_string())),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new("explorer-grouping")
                            .ghost()
                            .small()
                            .icon(Lucide::Layers)
                            .tooltip(format!(
                                "Grouping: {} (click to switch)",
                                self.grouping.label()
                            ))
                            .accessibility_label(format!("Grouping: {}", self.grouping.label()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.grouping = this.grouping.next();
                                crate::theme::persist_explorer_grouping(this.grouping, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("explorer-new-connection")
                            .ghost()
                            .small()
                            .icon(Lucide::Plus)
                            .tooltip("New…")
                            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                                let target = console_target.clone();
                                let query_target = target.clone();
                                let query_entity = entity.clone();
                                let menu = menu
                                    .item(
                                        PopupMenuItem::new("Query Console")
                                            .icon(Lucide::SquareTerminal)
                                            .action(Box::new(NewQueryConsole))
                                            .disabled(target.is_none())
                                            .on_click(move |_, _, cx| {
                                                let Some((connection_id, database)) =
                                                    query_target.clone()
                                                else {
                                                    return;
                                                };
                                                let _ = query_entity.update(cx, |_, cx| {
                                                    cx.emit(ExplorerEvent::NewConsole {
                                                        connection_id,
                                                        database,
                                                    });
                                                });
                                            }),
                                    )
                                    .separator();
                                let data_source_entity = entity.clone();
                                let import_dbeaver_entity = entity.clone();
                                let import_datagrip_entity = entity.clone();
                                service_menu::service_menu_with_import(
                                    menu,
                                    move |kind, _, cx| {
                                        let _ = data_source_entity.update(cx, |_, cx| {
                                            cx.emit(ExplorerEvent::NewDataSource(kind));
                                        });
                                    },
                                    move |_, cx| {
                                        let _ = import_dbeaver_entity.update(cx, |_, cx| {
                                            cx.emit(ExplorerEvent::ImportFromDbeaver);
                                        });
                                    },
                                    move |_, cx| {
                                        let _ = import_datagrip_entity.update(cx, |_, cx| {
                                            cx.emit(ExplorerEvent::ImportFromDataGrip);
                                        });
                                    },
                                )
                            }),
                    ),
            )
    }

    fn render_filter(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        div().flex_shrink_0().px_2().pb_2().child(
            Input::new(&self.filter_input)
                .small()
                .h(px(28.))
                .w_full()
                .cleanable(true)
                .prefix(
                    Icon::from(Lucide::Search)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                ),
        )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        v_flex()
            .gap_3()
            .p_4()
            .items_start()
            .child(
                Icon::from(Lucide::Database)
                    .small()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No connections yet. Add one to explore its objects."),
            )
            .child(
                Button::new("explorer-add-connection")
                    .primary()
                    .w_full()
                    .icon(Lucide::Plus)
                    .label("Add Connection")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(NewConnection), cx);
                    }),
            )
            .into_any_element()
    }
}

/// Relation metadata when `row` is a selectable non-view table row.
fn relation_multi_target(row: &ExplorerRow) -> Option<(Uuid, String, TableId)> {
    if row.document {
        return None;
    }
    match &row.kind {
        NodeKind::Relation {
            connection_id,
            database,
            table,
            is_view,
        } if !*is_view => Some((
            *connection_id,
            database.clone(),
            TableId {
                schema: table.schema.clone().unwrap_or_default(),
                name: table.name.clone(),
            },
        )),
        _ => None,
    }
}

/// Whether a catalog entry was never fetched, so an expanded node still has to load it.
fn never_loaded<T>(entry: Option<&Loadable<T>>) -> bool {
    matches!(entry, None | Some(Loadable::NotLoaded))
}

/// Whether an expanded row below its connection lost the catalog entry it renders.
///
/// A refresh or a reconnect clears the loaded data while the expansion state is kept, so only
/// entries that were never loaded (or whose parent was just cleared) are requested again: a
/// failed entry keeps its inline error and its explicit retry. A database is reloaded as soon as
/// its own session is neither connecting nor failed, so an expanded database survives a reload of
/// its connection without failing a table load against a provider that does not exist.
fn needs_reload(
    kind: &NodeKind,
    catalog: &Catalog,
    database_status: impl Fn(&str) -> ConnectionStatus,
) -> bool {
    match kind {
        NodeKind::Database { name, .. } => {
            // An idle database is reopened by the request below; a session that is already
            // connecting or failed keeps its loading or error row instead of a duplicate request.
            if matches!(
                database_status(name),
                ConnectionStatus::Connecting | ConnectionStatus::Failed(_)
            ) {
                return false;
            }
            if never_loaded(catalog.tables(Some(name), None)) {
                return true;
            }
            if catalog.supports_documents {
                // MongoDB has no routines or sequences; waiting for them would reload forever.
                return false;
            }
            catalog
                .tables(Some(name), None)
                .is_some_and(Loadable::is_loaded)
                && (never_loaded(catalog.routines(Some(name)))
                    || never_loaded(catalog.sequences(Some(name))))
        }
        NodeKind::Schema { database, .. }
        | NodeKind::TablesFolder { database, .. }
        | NodeKind::ViewsFolder { database, .. } => {
            never_loaded(catalog.tables(Some(database), None))
        }
        NodeKind::RoutinesFolder { database, .. } => never_loaded(catalog.routines(Some(database))),
        NodeKind::SequencesFolder { database, .. } => {
            never_loaded(catalog.sequences(Some(database)))
        }
        NodeKind::Relation {
            database, table, ..
        }
        | NodeKind::ColumnsFolder {
            database, table, ..
        }
        | NodeKind::TableGroup {
            database, table, ..
        } => {
            let key = TableKey::from_ref(Some(database.clone()), table);
            never_loaded(catalog.details(&key))
        }
        NodeKind::ServerObjectsFolder { .. } => catalog
            .admin_kinds
            .iter()
            .copied()
            .filter(|kind| !kind.is_database_scoped())
            .any(|kind| never_loaded(catalog.admin_objects(None, kind))),
        NodeKind::AdminFolder { database, kind, .. } => {
            never_loaded(catalog.admin_objects(database.as_deref(), *kind))
        }
        NodeKind::NamespacesFolder { .. } => {
            matches!(catalog.resource_roots(), Loadable::NotLoaded)
        }
        NodeKind::Namespace { name, .. } => RESOURCE_CHILD_KINDS
            .iter()
            .any(|kind| never_loaded(catalog.resource_children(name, kind))),
        NodeKind::ResourceFolder {
            namespace, kind, ..
        } => never_loaded(catalog.resource_children(namespace, kind)),
        _ => false,
    }
}

/// The command double-clicking (or pressing Enter on) a resource row runs.
fn resource_action(connection_id: Uuid, summary: &ResourceSummary) -> ExplorerEvent {
    let title = match &summary.reference.namespace {
        Some(namespace) => format!("{namespace}/{}", summary.reference.name),
        None => summary.reference.name.clone(),
    };
    match summary.reference.kind {
        ResourceKind::Pod | ResourceKind::Deployment => {
            let container = if summary.reference.kind == ResourceKind::Pod {
                summary.containers.first().cloned()
            } else {
                None
            };
            ExplorerEvent::OpenLogs {
                connection_id,
                target: LogTarget {
                    kind: Some(summary.reference.kind.clone()),
                    namespace: summary.reference.namespace.clone(),
                    name: summary.reference.name.clone(),
                    container,
                },
                title,
            }
        }
        _ => ExplorerEvent::InspectResource {
            connection_id,
            reference: summary.reference.clone(),
        },
    }
}

impl Focusable for ObjectExplorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ObjectExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let total = self.profiles.read(cx).profiles.len();
        let rows = self.visible_rows(cx);

        let body: AnyElement = if total == 0 {
            self.render_empty_state(cx)
        } else if rows.is_empty() {
            h_flex()
                .gap_2()
                .p_3()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(
                    Icon::from(Lucide::Search)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                )
                .child("No objects match the filter.")
                .into_any_element()
        } else {
            let selected = self.selected.clone();
            let multi = self.multi.clone();
            let focused = self.focus_handle.is_focused(window);
            let entity = cx.entity().downgrade();
            let rows = std::rc::Rc::new(rows);
            let item_count = rows.len();
            uniform_list("explorer-rows", item_count, move |range, window, cx| {
                range
                    .map(|index| {
                        let row = rows[index].clone();
                        let is_selected =
                            is_row_highlighted(selected.as_ref(), multi.as_ref(), &row.id);
                        row::explorer_row(&row, is_selected, focused, &entity, window, cx)
                    })
                    .collect::<Vec<_>>()
            })
            .track_scroll(&self.scroll_handle)
            .size_full()
            .into_any_element()
        };

        v_flex()
            .id("object-explorer")
            .key_context("ObjectExplorer")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.tokens.sidebar)
            .text_color(theme.sidebar_foreground)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.focus_handle.is_focused(window) {
                    return;
                }
                if this.handle_key(event, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(self.render_header(total, cx))
            .child(self.render_filter(cx))
            .child(v_flex().flex_1().min_h_0().w_full().child(body))
    }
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
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px};
    use kestrel_core::{
        AdminObject, AdminObjectKind, AdminObjectList, AuthMethod, CollectionIndexInfo,
        CollectionRef, CollectionType, ColumnMeta, ConnectionProfile, ConnectionProvider,
        CoreError, CoreResult, DocumentAggregateRequest, DocumentFindRequest, DocumentPage,
        DocumentProvider, Environment, InMemoryProfileStore, InMemorySecretStore, LinkedServerInfo,
        PrincipalInfo, ProfileService, ProviderFactory, ProviderRegistry, QueryRequest,
        ResourceDetail, ResourceKind, ResourceProvider, ResourceRef, ResourceSummary,
        RoleAttributes, RoleInfo, RoutineKind, RoutineRef, SecretKey, SecretStore, SequenceRef,
        ServiceKind, SqlAdminProvider, SqlProvider, TableId, TableRef, TablespaceInfo,
        TabularResult,
    };
    use uuid::Uuid;

    use super::{ExplorerEvent, NodeId, ObjectExplorer, is_row_highlighted};
    use crate::connections::{
        CatalogScope, ConnectionEvent, ConnectionManager, ConnectionStatus, Loadable, TableKey,
    };
    use crate::runtime::TokioRuntime;
    use crate::state::{AppServices, ProfilesModel};

    fn sample_profile(name: &str) -> ConnectionProfile {
        ConnectionProfile::new(
            name,
            ServiceKind::Postgres,
            Environment::Dev,
            "localhost",
            AuthMethod::Credentials {
                username: "kestrel".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    /// Provider that lists two databases and names its tables after the database it serves.
    ///
    /// The naming is what makes the test prove that the table list of a secondary database was
    /// read through that database's own session.
    struct TwoDatabaseProvider {
        profile: ConnectionProfile,
    }

    #[async_trait]
    impl ConnectionProvider for TwoDatabaseProvider {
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
    impl SqlProvider for TwoDatabaseProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["postgres".to_string(), "analytics".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            let database = self.profile.database.as_deref().unwrap_or("default");
            Ok(vec![TableRef {
                schema: Some("public".to_string()),
                name: format!("{database}_table"),
                kind: "table".to_string(),

                row_estimate: None,
            }])
        }

        async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(vec![ColumnMeta::new(format!("{}_id", table.name))])
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct MultiTableProvider {
        profile: ConnectionProfile,
    }

    #[async_trait]
    impl ConnectionProvider for MultiTableProvider {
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
    impl SqlProvider for MultiTableProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["app".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(["alpha", "beta", "gamma"]
                .into_iter()
                .map(|name| TableRef {
                    schema: Some("public".to_string()),
                    name: name.to_string(),
                    kind: "table".to_string(),

                    row_estimate: None,
                })
                .collect())
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct MultiTableFactory;

    #[async_trait]
    impl ProviderFactory for MultiTableFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(MultiTableProvider {
                profile: profile.clone(),
            }))
        }
    }

    #[derive(Default)]
    struct CatalogProviderCounters {
        details: AtomicUsize,
        routines: AtomicUsize,
        sequences: AtomicUsize,
    }

    /// Provider with one table, one routine and one sequence for reload tests.
    struct CatalogProvider {
        profile: ConnectionProfile,
        counters: Arc<CatalogProviderCounters>,
    }

    #[async_trait]
    impl ConnectionProvider for CatalogProvider {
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
    impl SqlProvider for CatalogProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["app".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(vec![
                TableRef {
                    schema: Some("public".to_string()),
                    name: "users".to_string(),
                    kind: "table".to_string(),
                    row_estimate: None,
                },
                TableRef {
                    schema: Some("public".to_string()),
                    name: "user_stats".to_string(),
                    kind: "view".to_string(),
                    row_estimate: None,
                },
            ])
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            self.counters.details.fetch_add(1, Ordering::SeqCst);
            Ok(vec![ColumnMeta::new("users_id")])
        }

        async fn list_routines(&self, _schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
            self.counters.routines.fetch_add(1, Ordering::SeqCst);
            Ok(vec![RoutineRef {
                schema: Some("public".to_string()),
                name: "refresh_reports".to_string(),
                kind: RoutineKind::Function,
                arguments: None,
                return_type: None,
            }])
        }

        async fn list_sequences(&self, _schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
            self.counters.sequences.fetch_add(1, Ordering::SeqCst);
            Ok(vec![SequenceRef {
                schema: Some("public".to_string()),
                name: "order_counter".to_string(),
                data_type: "bigint".to_string(),
                start_value: Some("1".to_string()),
                increment: Some("1".to_string()),
                current_value: Some("1".to_string()),
            }])
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct CatalogFactory {
        counters: Arc<CatalogProviderCounters>,
    }

    #[async_trait]
    impl ProviderFactory for CatalogFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(CatalogProvider {
                profile: profile.clone(),
                counters: self.counters.clone(),
            }))
        }
    }

    fn catalog_profile() -> ConnectionProfile {
        let mut profile = sample_profile("Local");
        profile.database = Some("app".to_string());
        profile
    }

    fn rich_factory() -> (Arc<CatalogProviderCounters>, Arc<dyn ProviderFactory>) {
        let counters = Arc::new(CatalogProviderCounters::default());
        let factory: Arc<dyn ProviderFactory> = Arc::new(CatalogFactory {
            counters: counters.clone(),
        });
        (counters, factory)
    }

    fn users_table() -> TableRef {
        TableRef {
            schema: Some("public".to_string()),
            name: "users".to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        }
    }

    fn users_details_key() -> TableKey {
        TableKey::from_ref(Some("app".to_string()), &users_table())
    }

    #[derive(Default)]
    struct MongoTestCounters {
        connects: AtomicUsize,
        doc_list_databases: AtomicUsize,
        doc_list_collections: AtomicUsize,
        doc_list_indexes: AtomicUsize,
        sql_list_databases: AtomicUsize,
        sql_list_tables: AtomicUsize,
        sql_list_routines: AtomicUsize,
        sql_list_sequences: AtomicUsize,
        sql_describe_table: AtomicUsize,
        sql_describe_object: AtomicUsize,
    }

    struct MongoTestProvider {
        profile: ConnectionProfile,
        counters: Arc<MongoTestCounters>,
    }

    #[async_trait]
    impl ConnectionProvider for MongoTestProvider {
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

        fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl DocumentProvider for MongoTestProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            self.counters
                .doc_list_databases
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec!["app".to_string(), "analytics".to_string()])
        }

        async fn list_collections(&self, database: &str) -> CoreResult<Vec<CollectionRef>> {
            self.counters
                .doc_list_collections
                .fetch_add(1, Ordering::SeqCst);
            match database {
                "app" => Ok(vec![
                    CollectionRef {
                        name: "users".to_string(),
                        collection_type: CollectionType::Collection,
                        doc_count_estimate: Some(12),
                    },
                    CollectionRef {
                        name: "orders".to_string(),
                        collection_type: CollectionType::Collection,
                        doc_count_estimate: Some(12_430),
                    },
                    CollectionRef {
                        name: "events".to_string(),
                        collection_type: CollectionType::TimeSeries,
                        doc_count_estimate: None,
                    },
                    CollectionRef {
                        name: "active_users".to_string(),
                        collection_type: CollectionType::View,
                        doc_count_estimate: None,
                    },
                ]),
                "analytics" => Ok(vec![CollectionRef {
                    name: "metrics".to_string(),
                    collection_type: CollectionType::Collection,
                    doc_count_estimate: Some(5),
                }]),
                _ => Ok(Vec::new()),
            }
        }

        async fn list_indexes(
            &self,
            database: &str,
            collection: &str,
        ) -> CoreResult<Vec<CollectionIndexInfo>> {
            self.counters
                .doc_list_indexes
                .fetch_add(1, Ordering::SeqCst);
            if database == "app" && collection == "orders" {
                Ok(vec![
                    CollectionIndexInfo {
                        name: "_id_".to_string(),
                        keys: vec![("_id".to_string(), "1".to_string())],
                        unique: true,
                        sparse: false,
                        ttl_seconds: None,
                        partial_filter_ejson: None,
                    },
                    CollectionIndexInfo {
                        name: "created_at_1".to_string(),
                        keys: vec![("createdAt".to_string(), "1".to_string())],
                        unique: false,
                        sparse: false,
                        ttl_seconds: Some(86400),
                        partial_filter_ejson: None,
                    },
                ])
            } else {
                Ok(Vec::new())
            }
        }

        async fn find_documents(&self, _request: DocumentFindRequest) -> CoreResult<DocumentPage> {
            Ok(DocumentPage {
                documents: Vec::new(),
                has_more: false,
                total: None,
                total_is_estimate: false,
                elapsed_ms: 0,
            })
        }

        async fn aggregate(&self, _request: DocumentAggregateRequest) -> CoreResult<DocumentPage> {
            Err(CoreError::Unsupported("not used"))
        }

        async fn insert_document(
            &self,
            _database: &str,
            _collection: &str,
            _doc_json: &str,
        ) -> CoreResult<String> {
            Err(CoreError::Unsupported("not used"))
        }

        async fn replace_document(
            &self,
            _database: &str,
            _collection: &str,
            _id_ejson: &str,
            _doc_json: &str,
        ) -> CoreResult<()> {
            Err(CoreError::Unsupported("not used"))
        }

        async fn delete_document(
            &self,
            _database: &str,
            _collection: &str,
            _id_ejson: &str,
        ) -> CoreResult<bool> {
            Err(CoreError::Unsupported("not used"))
        }
    }

    #[async_trait]
    impl SqlProvider for MongoTestProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            self.counters
                .sql_list_databases
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec!["sql_db".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            self.counters.sql_list_tables.fetch_add(1, Ordering::SeqCst);
            Ok(vec![TableRef {
                schema: None,
                name: "sql_table".to_string(),
                kind: "table".to_string(),
                row_estimate: None,
            }])
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            self.counters
                .sql_describe_table
                .fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }

        async fn describe_object(&self, _name: &str) -> CoreResult<kestrel_core::ObjectDetails> {
            self.counters
                .sql_describe_object
                .fetch_add(1, Ordering::SeqCst);
            Err(CoreError::Unsupported("not used"))
        }

        async fn list_routines(&self, _schema: Option<&str>) -> CoreResult<Vec<RoutineRef>> {
            self.counters
                .sql_list_routines
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec![RoutineRef {
                schema: None,
                name: "sql_routine".to_string(),
                kind: RoutineKind::Function,
                arguments: None,
                return_type: None,
            }])
        }

        async fn list_sequences(&self, _schema: Option<&str>) -> CoreResult<Vec<SequenceRef>> {
            self.counters
                .sql_list_sequences
                .fetch_add(1, Ordering::SeqCst);
            Ok(vec![SequenceRef {
                schema: None,
                name: "sql_sequence".to_string(),
                data_type: "bigint".to_string(),
                start_value: None,
                increment: None,
                current_value: None,
            }])
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct MongoTestFactory {
        counters: Arc<MongoTestCounters>,
    }

    #[async_trait]
    impl ProviderFactory for MongoTestFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::MongoDb
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            self.counters.connects.fetch_add(1, Ordering::SeqCst);
            Ok(Arc::new(MongoTestProvider {
                profile: profile.clone(),
                counters: self.counters.clone(),
            }))
        }
    }

    fn mongo_profile() -> ConnectionProfile {
        let mut profile = sample_profile("Mongo");
        profile.kind = ServiceKind::MongoDb;
        profile.database = Some("app".to_string());
        profile
    }

    /// Expands the MongoDB connection and its Databases folder, waiting for the default database
    /// collections.
    fn expand_mongo_base(
        explorer: &Entity<ObjectExplorer>,
        connections: &Entity<ConnectionManager>,
        id: Uuid,
        vcx: &mut VisualTestContext,
    ) {
        click_row(explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.is_connected(id)
                    && manager.catalog(id).is_some_and(|catalog| {
                        catalog.databases().is_loaded()
                            && catalog
                                .tables(Some("app"), None)
                                .is_some_and(Loadable::is_loaded)
                    })
            })
        });
        click_row(explorer, vcx, &NodeId::databases(id));
        click_row(explorer, vcx, &NodeId::database(id, "app"));
        vcx.run_until_parked();
    }

    struct TwoDatabaseFactory;

    #[async_trait]
    impl ProviderFactory for TwoDatabaseFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(TwoDatabaseProvider {
                profile: profile.clone(),
            }))
        }
    }

    const ADMIN_ALL_KINDS: &[AdminObjectKind] = &[
        AdminObjectKind::Roles,
        AdminObjectKind::Tablespaces,
        AdminObjectKind::DatabasePrincipals,
    ];
    const ADMIN_ROLES_ONLY: &[AdminObjectKind] = &[AdminObjectKind::Roles];

    #[derive(Default)]
    struct AdminTestCounters {
        calls: std::sync::Mutex<Vec<(Option<String>, AdminObjectKind)>>,
        fail_kind: std::sync::Mutex<Option<AdminObjectKind>>,
    }

    impl AdminTestCounters {
        fn calls(&self) -> Vec<(Option<String>, AdminObjectKind)> {
            self.calls.lock().expect("admin test counters lock").clone()
        }

        fn set_fail(&self, kind: Option<AdminObjectKind>) {
            *self.fail_kind.lock().expect("admin fail lock") = kind;
        }
    }

    struct AdminTestProvider {
        profile: ConnectionProfile,
        counters: Arc<AdminTestCounters>,
        kinds: &'static [AdminObjectKind],
    }

    #[async_trait]
    impl ConnectionProvider for AdminTestProvider {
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
    impl SqlProvider for AdminTestProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["app".to_string(), "analytics".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(Vec::new())
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    fn admin_principal_info(name: &str, is_role: bool) -> PrincipalInfo {
        PrincipalInfo {
            name: name.to_string(),
            type_code: if is_role { "R" } else { "S" }.to_string(),
            type_desc: if is_role { "SQL_ROLE" } else { "SQL_LOGIN" }.to_string(),
            is_role,
            is_fixed: is_role,
            is_disabled: is_role,
            default_database: None,
            default_schema: None,
            login_name: None,
            owner: None,
        }
    }

    #[async_trait]
    impl SqlAdminProvider for AdminTestProvider {
        fn admin_object_kinds(&self) -> &'static [AdminObjectKind] {
            self.kinds
        }

        async fn list_admin_objects(&self, kind: AdminObjectKind) -> CoreResult<AdminObjectList> {
            self.counters
                .calls
                .lock()
                .expect("admin test counters lock")
                .push((self.profile.database.clone(), kind));
            if *self.counters.fail_kind.lock().expect("admin fail lock") == Some(kind) {
                return Err(CoreError::Connection("admin query failed".to_string()));
            }
            let objects = match kind {
                AdminObjectKind::Roles => vec![
                    AdminObject::Role(RoleInfo {
                        name: "analyst".to_string(),
                        comment: Some("analytics role".to_string()),
                        attributes: RoleAttributes {
                            can_login: true,
                            ..RoleAttributes::default()
                        },
                        is_system: false,
                    }),
                    AdminObject::Role(RoleInfo {
                        name: "auditor".to_string(),
                        comment: None,
                        attributes: RoleAttributes::default(),
                        is_system: false,
                    }),
                ],
                AdminObjectKind::Tablespaces => vec![AdminObject::Tablespace(TablespaceInfo {
                    name: "fast".to_string(),
                    owner: "postgres".to_string(),
                    location: Some("/data".to_string()),
                    comment: Some("ssd".to_string()),
                })],
                AdminObjectKind::DatabasePrincipals => {
                    vec![AdminObject::Principal(admin_principal_info(
                        "app_user", false,
                    ))]
                }
                AdminObjectKind::ServerPrincipals => {
                    vec![AdminObject::Principal(admin_principal_info("sa", false))]
                }
                AdminObjectKind::LinkedServers => {
                    vec![AdminObject::LinkedServer(LinkedServerInfo {
                        name: "reporting".to_string(),
                        product: Some("SQL Server".to_string()),
                        provider: Some("MSOLEDBSQL".to_string()),
                        data_source: Some("host".to_string()),
                        catalog: Some("app".to_string()),
                    })]
                }
            };
            Ok(AdminObjectList {
                objects,
                partial: false,
            })
        }
    }

    struct AdminTestFactory {
        counters: Arc<AdminTestCounters>,
        kinds: &'static [AdminObjectKind],
    }

    #[async_trait]
    impl ProviderFactory for AdminTestFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(AdminTestProvider {
                profile: profile.clone(),
                counters: self.counters.clone(),
                kinds: self.kinds,
            }))
        }
    }

    fn admin_factory(
        kinds: &'static [AdminObjectKind],
    ) -> (Arc<AdminTestCounters>, Arc<dyn ProviderFactory>) {
        let counters = Arc::new(AdminTestCounters::default());
        let factory: Arc<dyn ProviderFactory> = Arc::new(AdminTestFactory {
            counters: counters.clone(),
            kinds,
        });
        (counters, factory)
    }

    fn admin_profile() -> ConnectionProfile {
        let mut profile = sample_profile("Local");
        profile.database = Some("app".to_string());
        profile
    }

    /// Expands the connection, databases folder and default `app` database.
    fn expand_admin_base(
        explorer: &Entity<ObjectExplorer>,
        connections: &Entity<ConnectionManager>,
        id: Uuid,
        vcx: &mut VisualTestContext,
    ) {
        click_row(explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.is_connected(id)
                    && manager
                        .catalog(id)
                        .is_some_and(|catalog| catalog.databases().is_loaded())
            })
        });
        click_row(explorer, vcx, &NodeId::databases(id));
        click_row(explorer, vcx, &NodeId::database(id, "app"));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .tables(Some("app"), None)
                        .is_some_and(Loadable::is_loaded)
                })
            })
        });
    }

    #[derive(Default)]
    struct FailingClusterCounters {
        roots: AtomicUsize,
        children: AtomicUsize,
    }

    /// Cluster provider whose namespace and resource lists always fail.
    struct FailingClusterProvider {
        profile_id: Uuid,
        counters: Arc<FailingClusterCounters>,
    }

    #[async_trait]
    impl ConnectionProvider for FailingClusterProvider {
        fn id(&self) -> Uuid {
            self.profile_id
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
    impl ResourceProvider for FailingClusterProvider {
        fn root_kinds(&self) -> &[ResourceKind] {
            &[ResourceKind::Namespace]
        }

        fn child_kinds(&self, _parent: &ResourceKind) -> &[ResourceKind] {
            &[]
        }

        async fn list(
            &self,
            kind: &ResourceKind,
            _namespace: Option<&str>,
        ) -> CoreResult<Vec<ResourceSummary>> {
            match kind {
                ResourceKind::Namespace => {
                    self.counters.roots.fetch_add(1, Ordering::SeqCst);
                }
                _ => {
                    self.counters.children.fetch_add(1, Ordering::SeqCst);
                }
            }
            Err(CoreError::Connection(
                "the API server is unavailable".to_string(),
            ))
        }

        async fn inspect(&self, _reference: &ResourceRef) -> CoreResult<ResourceDetail> {
            Err(CoreError::Connection(
                "the API server is unavailable".to_string(),
            ))
        }
    }

    struct FailingClusterFactory {
        counters: Arc<FailingClusterCounters>,
    }

    #[async_trait]
    impl ProviderFactory for FailingClusterFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Kubernetes
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(FailingClusterProvider {
                profile_id: profile.id,
                counters: self.counters.clone(),
            }))
        }
    }

    fn cluster_profile(name: &str) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            name,
            ServiceKind::Kubernetes,
            Environment::Dev,
            "",
            AuthMethod::Kubeconfig {
                path: None,
                context: "kind".to_string(),
            },
        );
        profile.database = Some("default".to_string());
        profile
    }

    /// Installs the services the connection manager needs to open sessions.
    fn install_services_with(cx: &mut gpui_kit::App, factory: Arc<dyn ProviderFactory>) {
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let profiles = Arc::new(ProfileService::new(
            Arc::new(InMemoryProfileStore::new()),
            secrets.clone(),
        ));
        let providers = ProviderRegistry::new();
        providers.register(factory);

        cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        cx.set_global(AppServices {
            profiles,
            secrets,
            providers: Arc::new(providers),
            ai: Arc::new(crate::test_support::TestAiAssistant::new()),
            startup_warning: None,
        });
    }

    /// Renders the explorer in a headless window.
    fn build(
        cx: &mut TestAppContext,
        profiles: Vec<ConnectionProfile>,
    ) -> (
        Entity<ObjectExplorer>,
        Entity<ProfilesModel>,
        &mut VisualTestContext,
    ) {
        build_with(cx, profiles, Arc::new(TwoDatabaseFactory))
    }

    fn build_with(
        cx: &mut TestAppContext,
        profiles: Vec<ConnectionProfile>,
        factory: Arc<dyn ProviderFactory>,
    ) -> (
        Entity<ObjectExplorer>,
        Entity<ProfilesModel>,
        &mut VisualTestContext,
    ) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            install_services_with(cx, factory);
        });
        // Connection results cross a real Tokio worker, so the test scheduler must not treat the
        // wakeups from those threads as non-determinism.
        cx.executor().allow_parking();

        let model = cx.new(|_| ProfilesModel::new(profiles, None));
        let connections = cx.new(|_| ConnectionManager::new(model.clone()));
        let captured: Rc<RefCell<Option<Entity<ObjectExplorer>>>> = Rc::default();
        let capture = captured.clone();
        let model_for_window = model.clone();

        let (_root, vcx) = cx.add_window_view(move |window, cx| {
            let explorer = cx.new(|cx| {
                ObjectExplorer::new(model_for_window.clone(), connections.clone(), window, cx)
            });
            *capture.borrow_mut() = Some(explorer.clone());
            Root::new(explorer, window, cx)
        });

        let explorer = captured
            .borrow_mut()
            .take()
            .expect("the window builds the explorer");
        (explorer, model, vcx)
    }

    /// Drives the test scheduler until `ready` holds, letting real I/O threads report back.
    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn explorer_renders_and_navigates_with_the_keyboard(cx: &mut TestAppContext) {
        let (explorer, _profiles, vcx) = build(cx, vec![sample_profile("Local")]);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert_eq!(rows.len(), 2, "one environment group and its connection");
        assert_eq!(rows[0].id.0, "env:dev");
        assert!(rows[0].expanded);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].label(), Some("Local"));

        // The explorer is focused, so the arrow keys drive the selection.
        let focus_handle = explorer.read_with(vcx, |explorer, _| explorer.focus_handle.clone());
        vcx.update(|window, cx| {
            focus_handle.focus(window, cx);
            window.press("down", cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            explorer.read_with(vcx, |explorer, _| explorer.selected.clone()),
            Some(super::NodeId::env_group(kestrel_core::Environment::Dev))
        );

        vcx.update(|window, cx| window.press("left", cx));
        vcx.run_until_parked();
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert_eq!(rows.len(), 1, "Left collapses the selected group");
        assert!(!rows[0].expanded);

        vcx.update(|window, cx| window.press("right", cx));
        vcx.run_until_parked();
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert_eq!(rows.len(), 2, "Right expands the selected group again");
    }

    #[gpui_kit::test]
    fn explorer_filter_narrows_the_rendered_tree(cx: &mut TestAppContext) {
        let (explorer, _profiles, vcx) = build(
            cx,
            vec![sample_profile("Analytics"), sample_profile("Billing")],
        );
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
            explorer.update(cx, |explorer, cx| {
                let filter = explorer.filter_input.clone();
                filter.update(cx, |input, cx| input.set_value("billing", window, cx));
            });
        });
        vcx.run_until_parked();

        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        let labels: Vec<_> = rows.iter().filter_map(|row| row.label()).collect();
        assert_eq!(
            labels,
            vec!["Development", "Billing"],
            "the matching connection stays while its sibling is pruned"
        );
    }

    #[gpui_kit::test]
    fn connection_actions_are_hidden_until_the_row_is_hovered(cx: &mut TestAppContext) {
        let (explorer, _profiles, vcx) = build(cx, vec![sample_profile("Local")]);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let connection = explorer
            .read_with(vcx, |explorer, cx| {
                explorer
                    .visible_rows(cx)
                    .into_iter()
                    .find(|row| matches!(row.kind, super::NodeKind::Connection { .. }))
            })
            .expect("the connection row is visible");
        // `debug_bounds` takes a `'static` selector, so the per-row names are leaked here.
        let row_selector: &'static str =
            Box::leak(format!("explorer-row-{}", connection.id.0).into_boxed_str());
        let strip_selector: &'static str =
            Box::leak(format!("{row_selector}-actions").into_boxed_str());
        let row_bounds = vcx.debug_bounds(row_selector).expect("the row is painted");
        let console_selector: &'static str =
            Box::leak(format!("{}-console", connection.id.0).into_boxed_str());

        // The strip is absolutely positioned, so it never reserves horizontal space and the row
        // content stays flush with the right edge. It also reaches the row's right edge so the
        // status dot of a connection cannot peek out beside the action icons on hover.
        let strip = vcx
            .debug_bounds(strip_selector)
            .expect("the strip is laid out inside the row");
        assert!(
            strip.right() >= row_bounds.right() && strip.right() <= row_bounds.right() + px(1.),
            "the strip covers the right edge of the row, got {strip:?} in {row_bounds:?}"
        );
        assert!(
            strip.right() > row_bounds.center().x,
            "the strip overlays the right side of the row, got {strip:?} in {row_bounds:?}"
        );
        // While the row is idle the strip is hidden: its buttons paint no hitbox, so they cannot
        // be clicked and they cannot show a tooltip.
        assert!(
            vcx.debug_bounds(console_selector).is_none(),
            "an idle row must not paint its action buttons"
        );

        vcx.update(|window, cx| window.simulate_mouse_move(row_bounds.center(), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = window.draw(cx);
        });

        let hovered_button = vcx
            .debug_bounds(console_selector)
            .expect("hovering the row paints its actions");
        assert!(
            hovered_button.left() > row_bounds.center().x
                && hovered_button.right() <= row_bounds.right(),
            "the action button sits on the right side of the row, got {hovered_button:?} in \
             {row_bounds:?}"
        );
    }

    #[gpui_kit::test]
    fn expanding_a_secondary_database_connects_it_and_lists_its_tables(cx: &mut TestAppContext) {
        let mut profile = sample_profile("Local");
        profile.database = Some("postgres".to_string());
        let id = profile.id;
        let (explorer, _profiles, vcx) = build(cx, vec![profile]);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        // Expanding the connection opens it and lists its databases.
        click_row(&explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.databases().is_loaded())
            })
        });

        // The database the profile opens on and the other one are both expandable rows.
        click_row(&explorer, vcx, &NodeId::databases(id));
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        for database in ["postgres", "analytics"] {
            let row = find_row(&rows, &NodeId::database(id, database));
            assert!(row.expandable, "{database} must be expandable");
        }

        // Expanding `analytics` opens its own session and loads its objects.
        click_row(&explorer, vcx, &NodeId::database(id, "analytics"));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.database_status(id, "analytics") == ConnectionStatus::Ready
                    && manager
                        .catalog(id)
                        .and_then(|catalog| catalog.tables(Some("analytics"), None))
                        .is_some_and(crate::connections::Loadable::is_loaded)
            })
        });
        assert!(
            connections.read_with(vcx, |manager, _| {
                manager.sql_for_database(id, Some("analytics")).is_some()
            }),
            "the secondary database has its own SQL capability"
        );

        expand_node(&explorer, vcx, &NodeId::schema(id, "analytics", "public"));
        expand_node(
            &explorer,
            vcx,
            &NodeId::tables_folder(id, "analytics", "public"),
        );
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert_eq!(
            find_row(
                &rows,
                &NodeId::relation(id, "analytics", "public", "analytics_table")
            )
            .label(),
            Some("analytics_table"),
            "the relation list is read through the database's own session"
        );
        assert!(
            !rows.iter().any(|row| row.label() == Some("postgres_table")),
            "the primary database's tables stay in their own subtree"
        );

        // Columns of a relation below the secondary database come from the same session.
        expand_node(
            &explorer,
            vcx,
            &NodeId::relation(id, "analytics", "public", "analytics_table"),
        );
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| {
                        catalog.columns(&crate::connections::TableKey::from_ref(
                            Some("analytics".to_string()),
                            &TableRef {
                                schema: Some("public".to_string()),
                                name: "analytics_table".to_string(),
                                kind: "table".to_string(),

                                row_estimate: None,
                            },
                        ))
                    })
                    .is_some_and(crate::connections::Loadable::is_loaded)
            })
        });
        let labels: Vec<String> = explorer
            .read_with(vcx, |explorer, cx| explorer.visible_rows(cx))
            .iter()
            .filter_map(|row| row.label().map(str::to_string))
            .collect();
        assert!(labels.iter().any(|label| label == "Columns"), "{labels:?}");
        expand_node(
            &explorer,
            vcx,
            &NodeId::columns_folder(id, "analytics", "public", "analytics_table"),
        );
        let labels: Vec<String> = explorer
            .read_with(vcx, |explorer, cx| explorer.visible_rows(cx))
            .iter()
            .filter_map(|row| row.label().map(str::to_string))
            .collect();
        assert!(
            labels.iter().any(|label| label == "analytics_table_id"),
            "{labels:?}"
        );
    }

    #[gpui_kit::test]
    fn mongodb_explorer_shows_collections_indexes_and_reuses_primary_session(
        cx: &mut TestAppContext,
    ) {
        let profile = mongo_profile();
        let id = profile.id;
        let counters = Arc::new(MongoTestCounters::default());
        let factory: Arc<dyn ProviderFactory> = Arc::new(MongoTestFactory {
            counters: counters.clone(),
        });
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();
        expand_mongo_base(&explorer, &connections, id, vcx);

        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        let tables = NodeId::tables_folder(id, "app", "");
        let collections_row = find_row(&rows, &tables);
        assert_eq!(collections_row.label(), Some("Collections"));
        assert!(collections_row.document);
        assert!(
            !rows.iter().any(|row| row.label() == Some("Tables")),
            "MongoDB shows Collections instead of Tables"
        );
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.kind, super::NodeKind::Schema { .. })),
            "MongoDB collections live directly below the database"
        );

        expand_node(&explorer, vcx, &tables);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        let orders = NodeId::relation(id, "app", "", "orders");
        let orders_row = find_row(&rows, &orders);
        assert!(orders_row.document);
        match &orders_row.kind {
            super::NodeKind::Relation { table, is_view, .. } => {
                assert_eq!(table.name, "orders");
                assert_eq!(table.kind, "collection");
                assert_eq!(table.row_estimate, Some(12_430));
                assert!(!is_view);
            }
            kind => panic!("expected a relation row, got {kind:?}"),
        }

        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&explorer, move |_, event: &ExplorerEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });

        // Expanding a second MongoDB database reuses the primary session and never calls SQL
        // routines/sequences.
        click_row(&explorer, vcx, &NodeId::database(id, "analytics"));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .tables(Some("analytics"), None)
                        .is_some_and(Loadable::is_loaded)
                })
            })
        });
        for _ in 0..4 {
            vcx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        vcx.run_until_parked();
        assert_eq!(counters.connects.load(Ordering::SeqCst), 1);
        assert_eq!(counters.doc_list_databases.load(Ordering::SeqCst), 1);
        assert_eq!(counters.doc_list_collections.load(Ordering::SeqCst), 2);
        for sql_counter in [
            &counters.sql_list_databases,
            &counters.sql_list_tables,
            &counters.sql_list_routines,
            &counters.sql_list_sequences,
            &counters.sql_describe_table,
            &counters.sql_describe_object,
        ] {
            assert_eq!(sql_counter.load(Ordering::SeqCst), 0);
        }
        assert!(connections.read_with(vcx, |manager, _| {
            manager.database_status(id, "analytics") == ConnectionStatus::Ready
                && manager.database_status(id, "app") == ConnectionStatus::Ready
        }));

        let analytics_tables = NodeId::tables_folder(id, "analytics", "");
        expand_node(&explorer, vcx, &analytics_tables);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::relation(id, "analytics", "", "metrics")),
            "the second database lists its own collections through the primary session"
        );

        // Double-clicking a MongoDB database only toggles it, never opening a SQL console.
        events.borrow_mut().clear();
        click_row_with(
            &explorer,
            vcx,
            &NodeId::database(id, "analytics"),
            Modifiers::default(),
            2,
        );
        assert!(
            events
                .borrow()
                .iter()
                .all(|event| !matches!(event, ExplorerEvent::OpenConsole { .. })),
            "MongoDB database double-click must not open a SQL console"
        );
        assert!(
            !explorer.read_with(vcx, |explorer, cx| {
                find_row(
                    &explorer.visible_rows(cx),
                    &NodeId::database(id, "analytics"),
                )
                .expanded
            }),
            "double-clicking a MongoDB database toggles it"
        );

        // Double-clicking a collection emits OpenTable for the document panel route.
        events.borrow_mut().clear();
        click_row_with(&explorer, vcx, &orders, Modifiers::default(), 2);
        assert!(
            events.borrow().iter().any(|event| matches!(
                event,
                ExplorerEvent::OpenTable { connection_id, database, table }
                    if *connection_id == id
                        && database.as_deref() == Some("app")
                        && table.name == "orders"
            )),
            "collection double-click emits OpenTable"
        );

        // Expanding a collection shows only the Indexes sub-folder, never Columns.
        expand_node(&explorer, vcx, &orders);
        let orders_ref = TableRef {
            schema: None,
            name: "orders".to_string(),
            kind: "collection".to_string(),
            row_estimate: Some(12_430),
        };
        let key = TableKey::from_ref(Some("app".to_string()), &orders_ref);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.details(&key))
                    .is_some_and(Loadable::is_loaded)
            })
        });
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter()
                .all(|row| !matches!(row.kind, super::NodeKind::ColumnsFolder { .. })),
            "MongoDB collections must not show a Columns folder"
        );
        assert!(
            !rows.iter().any(|row| row.label() == Some("Columns")),
            "no Columns row is rendered for MongoDB"
        );
        let indexes = NodeId::table_group(id, "app", "", "orders", super::TableGroupKind::Indexes);
        let indexes_row = find_row(&rows, &indexes);
        assert_eq!(indexes_row.label(), Some("Indexes"));
        expand_node(&explorer, vcx, &indexes);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::index(id, "app", "", "orders", "_id_")),
            "index rows are rendered below Indexes"
        );
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::index(id, "app", "", "orders", "created_at_1"))
        );
        assert_eq!(counters.doc_list_indexes.load(Ordering::SeqCst), 1);

        // Ctrl-clicking a collection must not start a SQL diagram multi-selection.
        let secondary = vcx.update(|_, cx| Modifiers::secondary_key(cx));
        click_row_with(&explorer, vcx, &orders, secondary, 1);
        assert!(explorer.read_with(vcx, |explorer, _| explorer.multi.is_none()));
    }

    #[gpui_kit::test]
    fn mongodb_explorer_filters_collections_and_collapses_while_filtering(cx: &mut TestAppContext) {
        let profile = mongo_profile();
        let id = profile.id;
        let counters = Arc::new(MongoTestCounters::default());
        let factory: Arc<dyn ProviderFactory> = Arc::new(MongoTestFactory {
            counters: counters.clone(),
        });
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();
        expand_mongo_base(&explorer, &connections, id, vcx);
        let tables = NodeId::tables_folder(id, "app", "");
        expand_node(&explorer, vcx, &tables);
        let orders = NodeId::relation(id, "app", "", "orders");
        vcx.run_until_parked();

        replace_filter_text(&explorer, vcx, "orders");
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &tables).expanded);
        assert_eq!(find_row(&rows, &tables).label(), Some("Collections"));
        assert!(
            rows.iter().any(|row| row.id == orders),
            "matching collection stays visible while filtering"
        );
        assert!(
            !rows.iter().any(|row| row.label() == Some("users")),
            "non-matching collections are pruned while filtering"
        );

        // Collapsing the Collections folder while filtering keeps the folder row visible and
        // hides its matching collection.
        click_row(&explorer, vcx, &tables);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(rows.iter().any(|row| row.id == tables));
        assert!(!find_row(&rows, &tables).expanded);
        assert!(rows.iter().all(|row| row.id != orders));
        assert!(explorer.read_with(vcx, |explorer, _| {
            explorer.filter_collapsed.contains(&tables)
        }));

        // Clicking it again re-expands it and brings the collection back.
        click_row(&explorer, vcx, &tables);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &tables).expanded);
        assert!(rows.iter().any(|row| row.id == orders));

        let database = NodeId::database(id, "app");
        click_row(&explorer, vcx, &database);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(!find_row(&rows, &database).expanded);
        assert!(rows.iter().all(|row| row.id != orders));
        click_row(&explorer, vcx, &database);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &database).expanded);
        assert!(rows.iter().any(|row| row.id == orders));

        replace_filter_text(&explorer, vcx, "");
        assert!(explorer.read_with(vcx, |explorer, _| explorer.filter_collapsed.is_empty()));
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert_eq!(find_row(&rows, &tables).label(), Some("Collections"));
        assert!(rows.iter().any(|row| row.id == orders));
        assert_eq!(counters.connects.load(Ordering::SeqCst), 1);
        assert_eq!(counters.doc_list_collections.load(Ordering::SeqCst), 1);
        assert_eq!(counters.sql_list_routines.load(Ordering::SeqCst), 0);
        assert_eq!(counters.sql_list_sequences.load(Ordering::SeqCst), 0);
    }

    #[gpui_kit::test]
    fn hiding_the_selected_database_moves_selection_to_the_databases_folder(
        cx: &mut TestAppContext,
    ) {
        let profile = sample_profile("Local");
        let id = profile.id;
        let (explorer, profiles, vcx) = build(cx, vec![profile]);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        click_row(&explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.databases().is_loaded())
            })
        });

        click_row(&explorer, vcx, &NodeId::databases(id));
        click_row(&explorer, vcx, &NodeId::database(id, "analytics"));
        assert_eq!(
            explorer.read_with(vcx, |explorer, _| explorer.selected.clone()),
            Some(NodeId::database(id, "analytics"))
        );

        profiles.update(vcx, |model, cx| {
            model.profiles[0].visible_databases = Some(vec!["postgres".to_string()]);
            cx.notify();
        });
        vcx.run_until_parked();

        assert_eq!(
            explorer.read_with(vcx, |explorer, _| explorer.selected.clone()),
            Some(NodeId::databases(id)),
            "hiding the selected database moves selection to its parent folder"
        );
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            !rows
                .iter()
                .any(|row| row.id == NodeId::database(id, "analytics")),
            "the hidden database disappears from the tree"
        );
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::database(id, "postgres")),
            "the default database stays visible"
        );
        match find_row(&rows, &NodeId::databases(id)).kind {
            super::NodeKind::DatabasesFolder { visible, total, .. } => {
                assert_eq!(visible, Some(1));
                assert_eq!(total, Some(2));
            }
            kind => panic!("expected the databases folder, got {kind:?}"),
        }
    }

    #[gpui_kit::test]
    fn catalog_events_do_not_retry_failed_resource_roots(cx: &mut TestAppContext) {
        let counters = Arc::new(FailingClusterCounters::default());
        let factory = Arc::new(FailingClusterFactory {
            counters: counters.clone(),
        });
        let profile = cluster_profile("cluster");
        let id = profile.id;
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        // Expanding the connection lists the namespaces once; the provider fails.
        click_row(&explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.resource_roots().error().is_some())
            })
        });
        assert_eq!(counters.roots.load(Ordering::SeqCst), 1);

        // Reopening the failed folder is handled by the inline error's Retry row; it must not
        // refetch the list on its own.
        click_row(&explorer, vcx, &NodeId::namespaces(id));
        vcx.run_until_parked();
        assert_eq!(
            counters.roots.load(Ordering::SeqCst),
            1,
            "opening a failed folder must not retry the failing request automatically"
        );

        // Catalog events used to put a failed entry back into `Loading`, which looped forever on
        // a persistent failure. The failed entry now waits for an explicit Retry / Refresh.
        connections.update(vcx, |_, cx| {
            cx.emit(ConnectionEvent::CatalogChanged(
                id,
                CatalogScope::ResourceRoots,
            ));
        });
        vcx.run_until_parked();
        assert_eq!(
            counters.roots.load(Ordering::SeqCst),
            1,
            "a catalog event must not retry a failed namespace list"
        );
        assert!(
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| matches!(catalog.resource_roots(), Loadable::Failed(_)))
            }),
            "the failed entry keeps its error instead of re-entering Loading"
        );
    }

    fn find_row(rows: &[super::ExplorerRow], id: &NodeId) -> super::ExplorerRow {
        rows.iter()
            .find(|row| &row.id == id)
            .cloned()
            .unwrap_or_else(|| panic!("row {id:?} is visible"))
    }

    /// Single-clicks a row the way the row's click handler does.
    fn click_row(explorer: &Entity<ObjectExplorer>, cx: &mut VisualTestContext, id: &NodeId) {
        click_row_with(explorer, cx, id, Modifiers::default(), 1);
    }

    fn click_row_with(
        explorer: &Entity<ObjectExplorer>,
        cx: &mut VisualTestContext,
        id: &NodeId,
        modifiers: Modifiers,
        click_count: usize,
    ) {
        let row = explorer.read_with(cx, |explorer, cx| find_row(&explorer.visible_rows(cx), id));
        cx.update(|window, cx| {
            explorer.update(cx, |explorer, cx| {
                explorer.on_row_click(row, click_count, modifiers, window, cx);
            });
        });
        cx.run_until_parked();
    }

    /// Expands a row through the disclosure arrow (`Right`, the chevron click).
    fn expand_node(explorer: &Entity<ObjectExplorer>, cx: &mut VisualTestContext, id: &NodeId) {
        let row = explorer.read_with(cx, |explorer, cx| find_row(&explorer.visible_rows(cx), id));
        explorer.update(cx, |explorer, cx| explorer.expand_row(&row, cx));
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn explorer_ctrl_and_shift_multi_select_tables_for_a_scoped_diagram(cx: &mut TestAppContext) {
        let mut profile = sample_profile("Multi");
        profile.database = Some("app".to_string());
        let id = profile.id;
        let factory: Arc<dyn ProviderFactory> = Arc::new(MultiTableFactory);
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let alpha = NodeId::relation(id, "app", "public", "alpha");
        let beta = NodeId::relation(id, "app", "public", "beta");
        let gamma = NodeId::relation(id, "app", "public", "gamma");

        vcx.update(|_, cx| {
            explorer.update(cx, |explorer, cx| explorer.reveal_connection(id, true, cx));
        });
        settle(vcx, |vcx| {
            explorer.read_with(vcx, |explorer, cx| {
                let rows = explorer.visible_rows(cx);
                [&alpha, &beta, &gamma]
                    .iter()
                    .all(|id| rows.iter().any(|row| &row.id == *id))
            })
        });

        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&explorer, move |_, event: &ExplorerEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });
        let secondary = vcx.update(|_, cx| Modifiers::secondary_key(cx));

        // Ctrl+double-click toggles multi-selection and must never open the table.
        click_row_with(&explorer, vcx, &beta, secondary, 2);
        assert!(
            events
                .borrow()
                .iter()
                .all(|event| !matches!(event, ExplorerEvent::OpenTable { .. })),
            "Ctrl+double-click must not emit OpenTable"
        );
        let multi = explorer
            .read_with(vcx, |explorer, _| explorer.multi.clone())
            .expect("Ctrl+click seeds multi-selection from the selected table");
        assert_eq!(multi.connection_id, id);
        assert_eq!(multi.database, "app");
        let mut ids: Vec<TableId> = multi.tables.values().cloned().collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                TableId {
                    schema: "public".to_string(),
                    name: "alpha".to_string(),
                },
                TableId {
                    schema: "public".to_string(),
                    name: "beta".to_string(),
                },
            ]
        );
        assert_eq!(
            explorer.read_with(vcx, |explorer, _| explorer.selected.clone()),
            Some(beta.clone())
        );
        assert_eq!(
            explorer.read_with(vcx, |explorer, _| explorer.anchor.clone()),
            Some(beta.clone())
        );

        click_row_with(&explorer, vcx, &gamma, secondary, 1);
        let multi = explorer
            .read_with(vcx, |explorer, _| explorer.multi.clone())
            .expect("Ctrl+click extends multi-selection");
        assert_eq!(multi.tables.len(), 3);

        // Ctrl+clicking a selected table toggles it off; it is still the focused row, but it
        // must not remain highlighted once it left the multi-selection.
        click_row_with(&explorer, vcx, &gamma, secondary, 1);
        assert_eq!(
            explorer.read_with(vcx, |explorer, _| {
                explorer.multi.as_ref().map(|multi| multi.tables.len())
            }),
            Some(2)
        );
        assert!(
            explorer.read_with(vcx, |explorer, _| {
                !is_row_highlighted(explorer.selected.as_ref(), explorer.multi.as_ref(), &gamma)
            }),
            "toggling a table off with Ctrl+click must remove its highlight"
        );
        assert!(
            explorer.read_with(vcx, |explorer, _| {
                is_row_highlighted(explorer.selected.as_ref(), explorer.multi.as_ref(), &alpha)
            }),
            "the remaining multi-selected tables must stay highlighted"
        );

        // Plain click clears multi-selection and anchors Shift-click range selection.
        click_row_with(&explorer, vcx, &alpha, Modifiers::default(), 1);
        assert!(
            explorer.read_with(vcx, |explorer, _| explorer.multi.is_none()),
            "plain click clears multi-selection"
        );
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        click_row_with(&explorer, vcx, &gamma, shift, 1);
        let multi = explorer
            .read_with(vcx, |explorer, _| explorer.multi.clone())
            .expect("Shift+click selects the range between anchor and clicked row");
        let mut ids: Vec<TableId> = multi.tables.values().cloned().collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                TableId {
                    schema: "public".to_string(),
                    name: "alpha".to_string(),
                },
                TableId {
                    schema: "public".to_string(),
                    name: "beta".to_string(),
                },
                TableId {
                    schema: "public".to_string(),
                    name: "gamma".to_string(),
                },
            ]
        );
        assert_eq!(
            explorer.read_with(vcx, |explorer, _| explorer.selected.clone()),
            Some(gamma.clone())
        );
        assert_eq!(
            explorer.read_with(vcx, |explorer, _| explorer.anchor.clone()),
            Some(alpha.clone()),
            "Shift+click keeps the original anchor"
        );

        // Filtering hides rows but must not drop the multi-selection.
        vcx.update(|window, cx| {
            explorer.update(cx, |explorer, cx| {
                let filter = explorer.filter_input.clone();
                filter.update(cx, |input, cx| input.set_value("gamma", window, cx));
            });
        });
        vcx.run_until_parked();
        assert!(
            explorer.read_with(vcx, |explorer, _| explorer
                .multi
                .as_ref()
                .map(|multi| multi.tables.len()))
                == Some(3),
            "filtering keeps the multi-selection"
        );
        vcx.update(|window, cx| {
            explorer.update(cx, |explorer, cx| {
                let filter = explorer.filter_input.clone();
                filter.update(cx, |input, cx| input.set_value("", window, cx));
            });
        });
        vcx.run_until_parked();

        // Plain double-click still opens the table and clears the multi-selection.
        events.borrow_mut().clear();
        click_row_with(&explorer, vcx, &beta, Modifiers::default(), 2);
        assert!(
            events
                .borrow()
                .iter()
                .any(|event| matches!(event, ExplorerEvent::OpenTable { .. })),
            "plain double-click still opens the table"
        );
        assert!(explorer.read_with(vcx, |explorer, _| explorer.multi.is_none()));
    }

    #[test]
    fn expanded_nodes_reload_only_entries_that_were_never_loaded() {
        use std::sync::Arc;
        use std::time::Instant;

        use kestrel_core::{ObjectDetails, TableRef};

        use super::{NodeKind, needs_reload};
        use crate::connections::{Catalog, ConnectionStatus, Loadable, TableKey};

        let ready = |_: &str| ConnectionStatus::Ready;
        let table = TableRef {
            schema: None,
            name: "users".to_string(),
            kind: "table".to_string(),

            row_estimate: None,
        };
        let key = TableKey::from_ref(Some("app".to_string()), &table);
        let database = NodeKind::Database {
            connection_id: uuid::Uuid::nil(),
            name: "app".to_string(),
            is_default: true,
        };
        let other_database = NodeKind::Database {
            connection_id: uuid::Uuid::nil(),
            name: "other".to_string(),
            is_default: false,
        };
        let relation = NodeKind::Relation {
            connection_id: uuid::Uuid::nil(),
            database: "app".to_string(),
            table: table.clone(),
            is_view: false,
        };

        let mut catalog = Catalog::default();
        // A refreshed catalog has no entries at all: every expanded node below it needs its data.
        assert!(needs_reload(&database, &catalog, ready));
        assert!(needs_reload(&relation, &catalog, ready));
        assert!(
            needs_reload(&other_database, &catalog, ready),
            "every database loads once its session is ready"
        );

        // An in-flight or finished load is not requested again.
        catalog
            .tables
            .insert((Some("app".to_string()), None), Loadable::Loading);
        catalog.details.insert(key.clone(), Loadable::Loading);
        assert!(!needs_reload(&database, &catalog, ready));
        assert!(!needs_reload(&relation, &catalog, ready));

        catalog.tables.insert(
            (Some("app".to_string()), None),
            Loadable::Loaded(vec![table.clone()], Instant::now()),
        );
        assert!(
            needs_reload(&database, &catalog, ready),
            "a loaded table list still needs the database's routines and sequences"
        );
        catalog.routines.insert(
            Some("app".to_string()),
            Loadable::Loaded(Vec::new(), Instant::now()),
        );
        catalog.sequences.insert(
            Some("app".to_string()),
            Loadable::Loaded(Vec::new(), Instant::now()),
        );
        catalog.details.insert(
            key.clone(),
            Loadable::Loaded(
                Arc::new(ObjectDetails {
                    schema: "public".to_string(),
                    name: "users".to_string(),
                    kind: "table".to_string(),
                    columns: Vec::new(),
                    indexes: Vec::new(),
                    foreign_keys: Vec::new(),
                    referenced_by: Vec::new(),
                    row_estimate: None,
                    triggers: Vec::new(),
                }),
                Instant::now(),
            ),
        );
        assert!(!needs_reload(&database, &catalog, ready));
        assert!(!needs_reload(&relation, &catalog, ready));

        // MongoDB has no routines or sequences: a loaded collection list is complete without
        // them, otherwise expanding a database would reload forever.
        let mut mongo_catalog = Catalog {
            supports_documents: true,
            ..Catalog::default()
        };
        mongo_catalog.tables.insert(
            (Some("app".to_string()), None),
            Loadable::Loaded(vec![table.clone()], Instant::now()),
        );
        assert!(
            !needs_reload(&database, &mongo_catalog, ready),
            "MongoDB databases must not wait for routines or sequences"
        );

        // A failure keeps its inline error row: reopening it is the user's explicit retry.
        catalog.tables.insert(
            (Some("app".to_string()), None),
            Loadable::Failed("boom".to_string()),
        );
        catalog
            .details
            .insert(key, Loadable::Failed("boom".to_string()));
        assert!(!needs_reload(&database, &catalog, ready));
        assert!(!needs_reload(&relation, &catalog, ready));

        // A database whose own session is not ready yet keeps its loading or error row instead of
        // failing a table load against a provider that does not exist; an idle one is reopened.
        let fresh = Catalog::default();
        assert!(needs_reload(&other_database, &fresh, |_| {
            ConnectionStatus::Idle
        }));
        assert!(!needs_reload(&other_database, &fresh, |_| {
            ConnectionStatus::Connecting
        }));
        assert!(!needs_reload(&other_database, &fresh, |_| {
            ConnectionStatus::Failed("no such database".to_string())
        }));

        // Leaves never load anything.
        assert!(!needs_reload(
            &NodeKind::Column {
                connection_id: uuid::Uuid::nil(),
                name: "id".to_string(),
                type_name: None,
                nullable: None,
                is_pk: false,
                is_fk: false,
            },
            &catalog,
            ready
        ));
    }

    #[gpui_kit::test]
    fn shift_selecting_across_an_expanded_table_selects_only_tables(cx: &mut TestAppContext) {
        let mut profile = sample_profile("Multi");
        profile.database = Some("app".to_string());
        let id = profile.id;
        let factory: Arc<dyn ProviderFactory> = Arc::new(MultiTableFactory);
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let alpha = NodeId::relation(id, "app", "public", "alpha");
        let beta = NodeId::relation(id, "app", "public", "beta");
        let gamma = NodeId::relation(id, "app", "public", "gamma");

        vcx.update(|_, cx| {
            explorer.update(cx, |explorer, cx| explorer.reveal_connection(id, true, cx));
        });
        settle(vcx, |vcx| {
            explorer.read_with(vcx, |explorer, cx| {
                let rows = explorer.visible_rows(cx);
                [&alpha, &beta, &gamma]
                    .iter()
                    .all(|id| rows.iter().any(|row| &row.id == *id))
            })
        });

        expand_node(&explorer, vcx, &beta);
        settle(vcx, |vcx| {
            explorer.read_with(vcx, |explorer, cx| {
                explorer
                    .visible_rows(cx)
                    .iter()
                    .any(|row| matches!(row.kind, super::NodeKind::ColumnsFolder { .. }))
            })
        });

        click_row_with(&explorer, vcx, &alpha, Modifiers::default(), 1);
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        click_row_with(&explorer, vcx, &gamma, shift, 1);

        let multi = explorer
            .read_with(vcx, |explorer, _| explorer.multi.clone())
            .expect("Shift+click selects the range across the expanded table");
        let mut ids: Vec<TableId> = multi.tables.values().cloned().collect();
        ids.sort();
        assert_eq!(
            ids,
            vec![
                TableId {
                    schema: "public".to_string(),
                    name: "alpha".to_string(),
                },
                TableId {
                    schema: "public".to_string(),
                    name: "beta".to_string(),
                },
                TableId {
                    schema: "public".to_string(),
                    name: "gamma".to_string(),
                },
            ],
            "child rows of the expanded table must be skipped by the range selection"
        );
        assert!(
            multi
                .tables
                .keys()
                .all(|id| [&alpha, &beta, &gamma].contains(&id)),
            "only table rows are selected"
        );
    }

    fn replace_filter_text(
        explorer: &Entity<ObjectExplorer>,
        vcx: &mut VisualTestContext,
        text: &str,
    ) {
        let filter = explorer.read_with(vcx, |explorer, _| explorer.filter_input.clone());
        vcx.update(|window, cx| {
            filter.update(cx, |input, cx| input.replace_all(text, window, cx));
        });
        vcx.run_until_parked();
    }

    #[gpui_kit::test]
    fn re_expanding_a_collapsed_tables_folder_reloads_expanded_relation_details(
        cx: &mut TestAppContext,
    ) {
        let profile = catalog_profile();
        let id = profile.id;
        let (_counters, factory) = rich_factory();
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            explorer.update(cx, |explorer, cx| explorer.reveal_connection(id, true, cx));
        });
        let users = NodeId::relation(id, "app", "public", "users");
        let tables = NodeId::tables_folder(id, "app", "public");
        settle(vcx, |vcx| {
            explorer.read_with(vcx, |explorer, cx| {
                explorer.visible_rows(cx).iter().any(|row| row.id == users)
            })
        });
        expand_node(&explorer, vcx, &users);
        settle(vcx, |vcx| {
            explorer.read_with(vcx, |explorer, cx| {
                explorer
                    .visible_rows(cx)
                    .iter()
                    .any(|row| matches!(row.kind, super::NodeKind::ColumnsFolder { .. }))
            })
        });

        click_row(&explorer, vcx, &tables);
        assert!(
            !explorer.read_with(vcx, |explorer, cx| {
                explorer.visible_rows(cx).iter().any(|row| row.id == users)
            }),
            "collapsing Tables hides the expanded relation"
        );

        vcx.update(|_, cx| {
            connections.update(cx, |manager, cx| {
                manager.refresh(
                    id,
                    CatalogScope::Tables {
                        database: Some("app".to_string()),
                        schema: None,
                    },
                    cx,
                );
            });
        });
        let key = users_details_key();
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .tables(Some("app"), None)
                        .is_some_and(Loadable::is_loaded)
                        && catalog
                            .routines(Some("app"))
                            .is_some_and(Loadable::is_loaded)
                        && catalog
                            .sequences(Some("app"))
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        assert!(
            !connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.details(&key))
                    .is_some_and(Loadable::is_loaded)
            }),
            "refreshing Tables clears the hidden relation details without reloading them"
        );

        click_row(&explorer, vcx, &tables);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.details(&key))
                    .is_some_and(Loadable::is_loaded)
            })
        });
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter()
                .any(|row| matches!(row.kind, super::NodeKind::ColumnsFolder { .. })),
            "re-expanding Tables must reload the expanded relation details: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| !matches!(
                &row.kind,
                super::NodeKind::InlineLoading { label } if label == "Loading details…"
            )),
            "the relation must not stay on Loading details: {rows:?}"
        );
    }

    #[gpui_kit::test]
    fn re_expanding_a_connection_reloads_expanded_database_routines_and_sequences(
        cx: &mut TestAppContext,
    ) {
        let profile = catalog_profile();
        let id = profile.id;
        let (counters, factory) = rich_factory();
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        click_row(&explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog.databases().is_loaded()
                        && catalog
                            .tables(Some("app"), None)
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        click_row(&explorer, vcx, &NodeId::databases(id));
        click_row(&explorer, vcx, &NodeId::database(id, "app"));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .routines(Some("app"))
                        .is_some_and(Loadable::is_loaded)
                        && catalog
                            .sequences(Some("app"))
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        click_row(&explorer, vcx, &NodeId::schema(id, "app", "public"));
        let labels: Vec<String> = explorer.read_with(vcx, |explorer, cx| {
            explorer
                .visible_rows(cx)
                .into_iter()
                .filter_map(|row| row.label().map(str::to_string))
                .collect()
        });
        assert!(labels.iter().any(|label| label == "Routines"), "{labels:?}");
        assert!(
            labels.iter().any(|label| label == "Sequences"),
            "{labels:?}"
        );

        click_row(&explorer, vcx, &NodeId::connection(id));
        assert!(explorer.read_with(vcx, |explorer, cx| {
            explorer.visible_rows(cx).iter().all(|row| {
                !matches!(
                    row.kind,
                    super::NodeKind::RoutinesFolder { .. }
                        | super::NodeKind::SequencesFolder { .. }
                )
            })
        }));

        let routines_before = counters.routines.load(Ordering::SeqCst);
        let sequences_before = counters.sequences.load(Ordering::SeqCst);
        vcx.update(|_, cx| {
            connections.update(cx, |manager, cx| manager.refresh(id, CatalogScope::All, cx));
        });
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog.databases().is_loaded()
                        && catalog
                            .tables(Some("app"), None)
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        assert!(
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    !catalog
                        .routines(Some("app"))
                        .is_some_and(Loadable::is_loaded)
                        && !catalog
                            .sequences(Some("app"))
                            .is_some_and(Loadable::is_loaded)
                })
            }),
            "hidden expanded database routines and sequences must not reload while collapsed"
        );
        assert_eq!(counters.routines.load(Ordering::SeqCst), routines_before);
        assert_eq!(counters.sequences.load(Ordering::SeqCst), sequences_before);

        click_row(&explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .routines(Some("app"))
                        .is_some_and(Loadable::is_loaded)
                        && catalog
                            .sequences(Some("app"))
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        assert_eq!(
            counters.routines.load(Ordering::SeqCst),
            routines_before + 1
        );
        assert_eq!(
            counters.sequences.load(Ordering::SeqCst),
            sequences_before + 1
        );
        let labels: Vec<String> = explorer.read_with(vcx, |explorer, cx| {
            explorer
                .visible_rows(cx)
                .into_iter()
                .filter_map(|row| row.label().map(str::to_string))
                .collect()
        });
        assert!(labels.iter().any(|label| label == "Routines"), "{labels:?}");
        assert!(
            labels.iter().any(|label| label == "Sequences"),
            "{labels:?}"
        );
    }

    #[gpui_kit::test]
    fn clearing_filter_after_refresh_reloads_hidden_expanded_nodes(cx: &mut TestAppContext) {
        let profile = catalog_profile();
        let id = profile.id;
        let (counters, factory) = rich_factory();
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            explorer.update(cx, |explorer, cx| explorer.reveal_connection(id, true, cx));
        });
        let users = NodeId::relation(id, "app", "public", "users");
        settle(vcx, |vcx| {
            explorer.read_with(vcx, |explorer, cx| {
                explorer.visible_rows(cx).iter().any(|row| row.id == users)
            })
        });
        expand_node(&explorer, vcx, &users);
        let key = users_details_key();
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.details(&key))
                    .is_some_and(Loadable::is_loaded)
            })
        });

        let details_before = counters.details.load(Ordering::SeqCst);
        let routines_before = counters.routines.load(Ordering::SeqCst);
        let sequences_before = counters.sequences.load(Ordering::SeqCst);
        replace_filter_text(&explorer, vcx, "zzz");
        assert!(
            !explorer.read_with(vcx, |explorer, cx| {
                explorer.visible_rows(cx).iter().any(|row| row.id == users)
            }),
            "the filter hides the expanded relation"
        );
        assert_eq!(
            counters.details.load(Ordering::SeqCst),
            details_before,
            "typing a filter must not load hidden nodes"
        );

        vcx.update(|_, cx| {
            connections.update(cx, |manager, cx| {
                manager.refresh(
                    id,
                    CatalogScope::Tables {
                        database: Some("app".to_string()),
                        schema: None,
                    },
                    cx,
                );
            });
        });
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .tables(Some("app"), None)
                        .is_some_and(Loadable::is_loaded)
                })
            })
        });
        let details_after_refresh = counters.details.load(Ordering::SeqCst);
        let routines_after_refresh = counters.routines.load(Ordering::SeqCst);
        let sequences_after_refresh = counters.sequences.load(Ordering::SeqCst);
        assert_eq!(
            details_after_refresh, details_before,
            "refreshing must not reload details hidden behind the filter"
        );
        assert_eq!(routines_after_refresh, routines_before);
        assert_eq!(sequences_after_refresh, sequences_before);
        assert!(connections.read_with(vcx, |manager, _| {
            manager.catalog(id).is_some_and(|catalog| {
                !catalog.details(&key).is_some_and(Loadable::is_loaded)
                    && !catalog
                        .routines(Some("app"))
                        .is_some_and(Loadable::is_loaded)
                    && !catalog
                        .sequences(Some("app"))
                        .is_some_and(Loadable::is_loaded)
            })
        }));

        replace_filter_text(&explorer, vcx, "zzzz");
        assert_eq!(
            counters.details.load(Ordering::SeqCst),
            details_after_refresh,
            "editing a non-empty filter must not load hidden nodes"
        );

        replace_filter_text(&explorer, vcx, "");
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog.details(&key).is_some_and(Loadable::is_loaded)
                        && catalog
                            .routines(Some("app"))
                            .is_some_and(Loadable::is_loaded)
                        && catalog
                            .sequences(Some("app"))
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        assert!(counters.details.load(Ordering::SeqCst) > details_after_refresh);
        assert!(counters.routines.load(Ordering::SeqCst) > routines_after_refresh);
        assert!(counters.sequences.load(Ordering::SeqCst) > sequences_after_refresh);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter()
                .any(|row| matches!(row.kind, super::NodeKind::ColumnsFolder { .. })),
            "clearing the filter must reload the hidden relation details: {rows:?}"
        );
        assert!(
            rows.iter().all(|row| !matches!(
                &row.kind,
                super::NodeKind::InlineLoading { label } if label == "Loading details…"
            )),
            "the relation must not stay on Loading details: {rows:?}"
        );
    }

    #[gpui_kit::test]
    fn filtering_allows_collapsing_and_re_expanding_any_node(cx: &mut TestAppContext) {
        let profile = catalog_profile();
        let id = profile.id;
        let (_counters, factory) = rich_factory();
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            explorer.update(cx, |explorer, cx| explorer.reveal_connection(id, true, cx));
        });
        let users = NodeId::relation(id, "app", "public", "users");
        let user_stats = NodeId::relation(id, "app", "public", "user_stats");
        let tables = NodeId::tables_folder(id, "app", "public");
        let views = NodeId::views_folder(id, "app", "public");
        let schema = NodeId::schema(id, "app", "public");
        let database = NodeId::database(id, "app");
        let connection = NodeId::connection(id);
        settle(vcx, |vcx| {
            explorer.read_with(vcx, |explorer, cx| {
                let rows = explorer.visible_rows(cx);
                rows.iter().any(|row| row.id == users)
                    && rows.iter().any(|row| row.id == user_stats)
            })
        });

        replace_filter_text(&explorer, vcx, "user");
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &tables).expanded);
        assert!(find_row(&rows, &views).expanded);
        assert!(rows.iter().any(|row| row.id == users));
        assert!(rows.iter().any(|row| row.id == user_stats));

        // Collapsing Views while filtering hides the matching view but keeps the Views row
        // visible with a collapsed chevron; Tables stays expanded.
        click_row(&explorer, vcx, &views);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(rows.iter().any(|row| row.id == views));
        assert!(!find_row(&rows, &views).expanded);
        assert!(rows.iter().all(|row| row.id != user_stats));
        assert!(find_row(&rows, &tables).expanded);
        assert!(rows.iter().any(|row| row.id == users));

        // Clicking Views again re-expands it and brings the matching view back.
        click_row(&explorer, vcx, &views);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &views).expanded);
        assert!(rows.iter().any(|row| row.id == user_stats));

        for (node, hidden) in [
            (
                &database,
                vec![schema.clone(), tables.clone(), users.clone()],
            ),
            (&schema, vec![tables.clone(), users.clone()]),
            (&connection, vec![NodeId::databases(id), database.clone()]),
        ] {
            click_row(&explorer, vcx, node);
            let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
            assert!(rows.iter().any(|row| row.id == *node));
            assert!(!find_row(&rows, node).expanded, "{node:?} collapses");
            for hidden in &hidden {
                assert!(
                    rows.iter().all(|row| row.id != *hidden),
                    "{hidden:?} is hidden below collapsed {node:?}"
                );
            }

            click_row(&explorer, vcx, node);
            settle(vcx, |vcx| {
                explorer.read_with(vcx, |explorer, cx| {
                    explorer.visible_rows(cx).iter().any(|row| row.id == users)
                })
            });
            let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
            assert!(find_row(&rows, node).expanded, "{node:?} re-expands");
            assert!(rows.iter().any(|row| row.id == users));
        }

        // Editing or clearing the filter resets filter_collapsed so the next search shows all
        // matches again.
        click_row(&explorer, vcx, &views);
        assert!(explorer.read_with(vcx, |explorer, _| {
            explorer.filter_collapsed.contains(&views)
        }));
        replace_filter_text(&explorer, vcx, "use");
        assert!(
            explorer.read_with(vcx, |explorer, _| explorer.filter_collapsed.is_empty()),
            "changing the filter clears filter_collapsed"
        );
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &views).expanded);
        assert!(rows.iter().any(|row| row.id == user_stats));

        click_row(&explorer, vcx, &views);
        replace_filter_text(&explorer, vcx, "");
        assert!(
            explorer.read_with(vcx, |explorer, _| explorer.filter_collapsed.is_empty()),
            "clearing the filter clears filter_collapsed"
        );
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(rows.iter().any(|row| row.id == views));
        assert!(!find_row(&rows, &views).expanded);
        click_row(&explorer, vcx, &views);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &views).expanded);
        assert!(rows.iter().any(|row| row.id == user_stats));
    }

    #[gpui_kit::test]
    fn admin_objects_load_lazily_and_database_principals_use_database_session(
        cx: &mut TestAppContext,
    ) {
        let profile = admin_profile();
        let id = profile.id;
        let (counters, factory) = admin_factory(ADMIN_ALL_KINDS);
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        expand_admin_base(&explorer, &connections, id, vcx);
        assert!(
            counters.calls().is_empty(),
            "connecting and expanding databases must not load administration objects"
        );

        let roles_folder = NodeId::admin_folder(id, None, AdminObjectKind::Roles);
        let tablespaces_folder = NodeId::admin_folder(id, None, AdminObjectKind::Tablespaces);
        let app_principals =
            NodeId::admin_folder(id, Some("app"), AdminObjectKind::DatabasePrincipals);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter()
                .any(|row| row.id == NodeId::server_objects_folder(id))
        );
        assert!(rows.iter().any(|row| row.id == app_principals));
        assert!(
            counters.calls().is_empty(),
            "showing admin folders loads nothing"
        );

        // Expanding Server Objects loads every server-level kind once.
        click_row(&explorer, vcx, &NodeId::server_objects_folder(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .admin_objects(None, AdminObjectKind::Roles)
                        .is_some_and(Loadable::is_loaded)
                        && catalog
                            .admin_objects(None, AdminObjectKind::Tablespaces)
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        let calls = counters.calls();
        assert_eq!(
            calls.len(),
            2,
            "only the two server-level kinds of the primary session load: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(_, kind)| *kind == AdminObjectKind::Roles)
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(_, kind)| *kind == AdminObjectKind::Tablespaces)
                .count(),
            1
        );
        assert!(
            calls
                .iter()
                .all(|(_, kind)| *kind != AdminObjectKind::DatabasePrincipals),
            "expanding Server Objects must not load database principals"
        );
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(rows.iter().any(|row| row.id == roles_folder));
        assert!(rows.iter().any(|row| row.id == tablespaces_folder));
        match &find_row(&rows, &roles_folder).kind {
            super::NodeKind::AdminFolder { count, .. } => assert_eq!(*count, Some(2)),
            kind => panic!("expected Roles folder, got {kind:?}"),
        }

        // Collapsing and re-expanding a loaded folder does not load again.
        click_row(&explorer, vcx, &NodeId::server_objects_folder(id));
        click_row(&explorer, vcx, &NodeId::server_objects_folder(id));
        vcx.run_until_parked();
        assert_eq!(counters.calls().len(), 2);

        click_row(&explorer, vcx, &roles_folder);
        let labels: Vec<_> = explorer
            .read_with(vcx, |explorer, cx| explorer.visible_rows(cx))
            .into_iter()
            .filter_map(|row| row.label().map(str::to_string))
            .collect();
        assert!(labels.iter().any(|label| label == "analyst"), "{labels:?}");
        assert!(labels.iter().any(|label| label == "auditor"), "{labels:?}");
        assert_eq!(counters.calls().len(), 2);

        // Expanding Database Principals loads through the database's own session.
        click_row(&explorer, vcx, &app_principals);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .admin_objects(Some("app"), AdminObjectKind::DatabasePrincipals)
                        .is_some_and(Loadable::is_loaded)
                })
            })
        });
        assert_eq!(counters.calls().len(), 3);
        assert_eq!(
            counters.calls().last(),
            Some(&(Some("app".to_string()), AdminObjectKind::DatabasePrincipals))
        );

        // The secondary database's Database Principals load through its own session.
        click_row(&explorer, vcx, &NodeId::database(id, "analytics"));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.database_status(id, "analytics") == ConnectionStatus::Ready
                    && manager
                        .catalog(id)
                        .and_then(|catalog| catalog.tables(Some("analytics"), None))
                        .is_some_and(Loadable::is_loaded)
            })
        });
        let analytics_principals =
            NodeId::admin_folder(id, Some("analytics"), AdminObjectKind::DatabasePrincipals);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter().any(|row| row.id == analytics_principals),
            "the analytics Database Principals folder is visible"
        );
        click_row(&explorer, vcx, &analytics_principals);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .admin_objects(Some("analytics"), AdminObjectKind::DatabasePrincipals)
                        .is_some_and(Loadable::is_loaded)
                })
            })
        });
        let calls = counters.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|(database, kind)| {
                    database.as_deref() == Some("analytics")
                        && *kind == AdminObjectKind::DatabasePrincipals
                })
                .count(),
            1
        );
        assert_eq!(
            calls.last(),
            Some(&(
                Some("analytics".to_string()),
                AdminObjectKind::DatabasePrincipals
            ))
        );
    }

    #[gpui_kit::test]
    fn reconnect_reloads_expanded_admin_folders(cx: &mut TestAppContext) {
        let profile = admin_profile();
        let id = profile.id;
        let (counters, factory) = admin_factory(ADMIN_ALL_KINDS);
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        expand_admin_base(&explorer, &connections, id, vcx);
        let app_principals =
            NodeId::admin_folder(id, Some("app"), AdminObjectKind::DatabasePrincipals);
        let roles_folder = NodeId::admin_folder(id, None, AdminObjectKind::Roles);
        click_row(&explorer, vcx, &NodeId::server_objects_folder(id));
        click_row(&explorer, vcx, &roles_folder);
        click_row(&explorer, vcx, &app_principals);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .admin_objects(None, AdminObjectKind::Roles)
                        .is_some_and(Loadable::is_loaded)
                        && catalog
                            .admin_objects(None, AdminObjectKind::Tablespaces)
                            .is_some_and(Loadable::is_loaded)
                        && catalog
                            .admin_objects(Some("app"), AdminObjectKind::DatabasePrincipals)
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });
        let calls_before = counters.calls();
        assert_eq!(calls_before.len(), 3, "{calls_before:?}");

        connections.update(vcx, |manager, cx| manager.disconnect(id, cx));
        connections.update(vcx, |manager, cx| manager.ensure_connected(id, cx));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.is_connected(id)
                    && manager.catalog(id).is_some_and(|catalog| {
                        catalog
                            .admin_objects(None, AdminObjectKind::Roles)
                            .is_some_and(Loadable::is_loaded)
                            && catalog
                                .admin_objects(None, AdminObjectKind::Tablespaces)
                                .is_some_and(Loadable::is_loaded)
                            && catalog
                                .admin_objects(Some("app"), AdminObjectKind::DatabasePrincipals)
                                .is_some_and(Loadable::is_loaded)
                    })
            })
        });
        let calls = counters.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|(_, kind)| *kind == AdminObjectKind::Roles)
                .count(),
            2,
            "reconnect reloads the expanded Roles folder once: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(_, kind)| *kind == AdminObjectKind::Tablespaces)
                .count(),
            2,
            "reconnect reloads the expanded Tablespaces folder once: {calls:?}"
        );
        assert_eq!(
            calls
                .iter()
                .filter(|(database, kind)| {
                    database.as_deref() == Some("app")
                        && *kind == AdminObjectKind::DatabasePrincipals
                })
                .count(),
            2,
            "reconnect reloads the expanded Database Principals folder once: {calls:?}"
        );
        let labels: Vec<_> = explorer
            .read_with(vcx, |explorer, cx| explorer.visible_rows(cx))
            .into_iter()
            .filter_map(|row| row.label().map(str::to_string))
            .collect();
        assert!(labels.iter().any(|label| label == "analyst"), "{labels:?}");
    }

    #[gpui_kit::test]
    fn failed_admin_kind_shows_inline_error_while_databases_work(cx: &mut TestAppContext) {
        let profile = admin_profile();
        let id = profile.id;
        let (counters, factory) = admin_factory(ADMIN_ROLES_ONLY);
        counters.set_fail(Some(AdminObjectKind::Roles));
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        expand_admin_base(&explorer, &connections, id, vcx);
        let roles_folder = NodeId::admin_folder(id, None, AdminObjectKind::Roles);
        click_row(&explorer, vcx, &NodeId::server_objects_folder(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                    .is_some_and(|entry| entry.error().is_some())
            })
        });
        click_row(&explorer, vcx, &roles_folder);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        let error_row = rows
            .iter()
            .find(|row| {
                matches!(
                    &row.kind,
                    super::NodeKind::InlineError { message, retry_scope, .. }
                        if message.contains("admin query failed")
                            && *retry_scope == CatalogScope::AdminObjects {
                                database: None,
                                kind: AdminObjectKind::Roles,
                            }
                )
            })
            .cloned()
            .unwrap_or_else(|| panic!("the failed Roles folder shows an inline error: {rows:?}"));
        assert!(
            rows.iter().any(|row| row.id == NodeId::databases(id))
                && rows.iter().any(|row| row.id == NodeId::database(id, "app")),
            "Databases still lists its databases while an admin kind failed: {rows:?}"
        );
        assert_eq!(counters.calls().len(), 1);

        counters.set_fail(None);
        click_row(&explorer, vcx, &error_row.id);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .and_then(|catalog| catalog.admin_objects(None, AdminObjectKind::Roles))
                    .is_some_and(Loadable::is_loaded)
            })
        });
        assert_eq!(counters.calls().len(), 2);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            rows.iter()
                .all(|row| !matches!(row.kind, super::NodeKind::InlineError { .. }))
        );
        assert!(rows.iter().any(|row| row.label() == Some("analyst")));
    }

    #[gpui_kit::test]
    fn filtering_admin_objects_skips_folder_labels_and_honors_collapse(cx: &mut TestAppContext) {
        let profile = admin_profile();
        let id = profile.id;
        let (counters, factory) = admin_factory(ADMIN_ALL_KINDS);
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        expand_admin_base(&explorer, &connections, id, vcx);
        click_row(&explorer, vcx, &NodeId::server_objects_folder(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .admin_objects(None, AdminObjectKind::Roles)
                        .is_some_and(Loadable::is_loaded)
                })
            })
        });
        let roles_folder = NodeId::admin_folder(id, None, AdminObjectKind::Roles);
        let analyst = NodeId::admin_object(id, None, AdminObjectKind::Roles, "analyst");
        replace_filter_text(&explorer, vcx, "role");
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row.kind, super::NodeKind::AdminFolder { .. })),
            "the Roles folder label is not a filter match: {rows:?}"
        );
        assert!(rows.iter().all(|row| row.label() != Some("Roles")));

        replace_filter_text(&explorer, vcx, "analyst");
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(rows.iter().any(|row| row.id == roles_folder));
        assert!(rows.iter().any(|row| row.id == analyst));

        click_row(&explorer, vcx, &roles_folder);
        assert!(explorer.read_with(vcx, |explorer, _| {
            explorer.filter_collapsed.contains(&roles_folder)
        }));
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(!find_row(&rows, &roles_folder).expanded);
        assert!(
            rows.iter().all(|row| row.id != analyst),
            "collapsing Roles while filtering hides matching roles"
        );

        click_row(&explorer, vcx, &roles_folder);
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(find_row(&rows, &roles_folder).expanded);
        assert!(rows.iter().any(|row| row.id == analyst));

        // Typing a filter for an unloaded admin kind must not trigger a load.
        let calls_before = counters.calls().len();
        replace_filter_text(&explorer, vcx, "app_user");
        assert_eq!(
            counters.calls().len(),
            calls_before,
            "filtering must never trigger admin loads"
        );
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(rows.iter().all(|row| row.id
            != NodeId::admin_folder(id, Some("app"), AdminObjectKind::DatabasePrincipals)));
    }

    #[gpui_kit::test]
    fn admin_rows_emit_role_and_principal_events(cx: &mut TestAppContext) {
        let profile = admin_profile();
        let id = profile.id;
        let (_counters, factory) = admin_factory(ADMIN_ALL_KINDS);
        let (explorer, _profiles, vcx) = build_with(cx, vec![profile], factory);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        expand_admin_base(&explorer, &connections, id, vcx);
        let roles_folder = NodeId::admin_folder(id, None, AdminObjectKind::Roles);
        let app_principals =
            NodeId::admin_folder(id, Some("app"), AdminObjectKind::DatabasePrincipals);
        click_row(&explorer, vcx, &NodeId::server_objects_folder(id));
        click_row(&explorer, vcx, &roles_folder);
        click_row(&explorer, vcx, &app_principals);
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager.catalog(id).is_some_and(|catalog| {
                    catalog
                        .admin_objects(None, AdminObjectKind::Roles)
                        .is_some_and(Loadable::is_loaded)
                        && catalog
                            .admin_objects(Some("app"), AdminObjectKind::DatabasePrincipals)
                            .is_some_and(Loadable::is_loaded)
                })
            })
        });

        let events = Rc::new(RefCell::new(Vec::new()));
        let events_for_subscription = events.clone();
        let _subscription = vcx.update(|_, cx| {
            cx.subscribe(&explorer, move |_, event: &ExplorerEvent, _| {
                events_for_subscription.borrow_mut().push(event.clone());
            })
        });

        let role = NodeId::admin_object(id, None, AdminObjectKind::Roles, "analyst");
        click_row_with(&explorer, vcx, &role, Modifiers::default(), 2);
        assert!(events.borrow().iter().any(|event| matches!(
            event,
            ExplorerEvent::OpenRole {
                connection_id,
                role: Some(role),
            } if *connection_id == id && role == "analyst"
        )));
        let focus_handle = explorer.read_with(vcx, |explorer, _| explorer.focus_handle.clone());
        vcx.update(|window, cx| {
            focus_handle.focus(window, cx);
            window.press("enter", cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            events
                .borrow()
                .iter()
                .filter(|event| matches!(event, ExplorerEvent::OpenRole { .. }))
                .count(),
            2,
            "double-click and Enter both open the selected role"
        );

        let principal = NodeId::admin_object(
            id,
            Some("app"),
            AdminObjectKind::DatabasePrincipals,
            "app_user",
        );
        click_row_with(&explorer, vcx, &principal, Modifiers::default(), 2);
        assert!(events.borrow().iter().any(|event| matches!(
            event,
            ExplorerEvent::InspectPrincipal {
                connection_id,
                database,
                kind,
                principal,
            } if *connection_id == id
                && database.as_deref() == Some("app")
                && *kind == AdminObjectKind::DatabasePrincipals
                && principal.name == "app_user"
        )));
        vcx.update(|window, cx| {
            focus_handle.focus(window, cx);
            window.press("enter", cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            events
                .borrow()
                .iter()
                .filter(|event| matches!(event, ExplorerEvent::InspectPrincipal { .. }))
                .count(),
            2,
            "double-click and Enter both inspect the selected principal"
        );
    }

    #[gpui_kit::test]
    fn providers_without_admin_capability_hide_server_objects(cx: &mut TestAppContext) {
        let mut profile = sample_profile("Local");
        profile.database = Some("postgres".to_string());
        let id = profile.id;
        let (explorer, _profiles, vcx) = build(cx, vec![profile]);
        let connections = explorer.read_with(vcx, |explorer, _| explorer.connections.clone());
        vcx.run_until_parked();

        click_row(&explorer, vcx, &NodeId::connection(id));
        settle(vcx, |vcx| {
            connections.read_with(vcx, |manager, _| {
                manager
                    .catalog(id)
                    .is_some_and(|catalog| catalog.databases().is_loaded())
            })
        });
        let rows = explorer.read_with(vcx, |explorer, cx| explorer.visible_rows(cx));
        assert!(rows.iter().all(|row| !matches!(
            row.kind,
            super::NodeKind::ServerObjectsFolder { .. } | super::NodeKind::AdminFolder { .. }
        )));
    }
}
