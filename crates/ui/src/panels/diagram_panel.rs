//! DataGrip-style interactive entity-relationship diagram panel.
//!
//! [`DiagramPanel`] loads a [`DiagramSchema`] through the SQL capability of its connection
//! session, lays it out deterministically with [`layout_er_diagram`], and renders it on an
//! interactive pan/zoom canvas with draggable table cards, hover/selection edge highlighting,
//! table search and column collapse/expand controls.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent, TitleStyle};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    ConnectionProfile, DiagramColumn, DiagramRelation, DiagramSchema, DiagramScope, DiagramTable,
    Environment, MAX_DIAGRAM_TABLES, SqlProvider, TableId,
};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::{ConnectionEvent, ConnectionManager, ConnectionStatus};
use crate::graph::er_layout::{
    ER_CARD_W, ER_COLLAPSED_COLS, ER_HEADER_H, ER_ROW_H, card_height, layout_er_diagram,
};
use crate::graph::paint::{
    paint_crows_foot, paint_dot_grid, paint_orthogonal_edge, paint_single_bar,
};
use crate::graph::viewport::{MAX_ZOOM, MIN_ZOOM, Viewport};
use crate::icons::{Lucide, service_brand_icon};
use crate::runtime;

/// Padding kept around fitted diagram content in screen pixels.
const DIAGRAM_FIT_PADDING: f32 = 48.0;
/// Multiplicative step used by the toolbar zoom buttons.
const DIAGRAM_ZOOM_STEP: f32 = 1.2;
/// Minimum screen-space distance used when hit-testing edges.
const EDGE_HIT_RADIUS: f32 = 7.0;
/// Corner radius of table cards at 100% zoom.
const CARD_RADIUS: f32 = 6.0;
/// Height of the compact single-row toolbar.
const TOOLBAR_HEIGHT: Pixels = px(40.0);

/// Loading state of a diagram panel.
#[derive(Debug, Clone)]
pub enum DiagramLoadState {
    /// The diagram is waiting for its connection or loading catalog metadata.
    Loading,
    /// The provider reported an error while loading the diagram.
    Error(String),
    /// The diagram schema is loaded and ready to render.
    Ready(Arc<DiagramSchema>),
}

/// Events emitted by [`DiagramPanel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagramPanelEvent {
    /// The panel left the dock; its owning tab can be forgotten.
    Closed(Uuid),
    /// The tab title changed after a profile edit.
    TitleChanged,
}

/// Active mouse drag gesture on the diagram canvas.
#[derive(Debug, Clone)]
enum DiagramDrag {
    /// Panning the canvas background.
    Pan { last_x: f32, last_y: f32 },
    /// Moving one table card.
    MoveTable {
        id: TableId,
        last_x: f32,
        last_y: f32,
    },
}

/// Screen-space prepaint payload handed from the canvas prepaint closure to its paint closure.
struct DiagramPrepaint {
    bounds: Bounds<Pixels>,
    viewport: Viewport,
}

/// One interactive ER diagram tab bound to a SQL connection and database scope.
pub struct DiagramPanel {
    profile: ConnectionProfile,
    connections: Entity<ConnectionManager>,
    database: Option<String>,
    scope: DiagramScope,
    load_state: DiagramLoadState,
    generation: u64,
    load_in_flight: bool,
    load_task: Option<Task<()>>,
    missing: bool,
    leased: bool,
    positions: HashMap<TableId, (f32, f32)>,
    viewport: Viewport,
    pending_fit: bool,
    canvas_bounds: Rc<Cell<Bounds<Pixels>>>,
    selected_table: Option<TableId>,
    hovered_edge: Option<usize>,
    selected_edge: Option<usize>,
    expanded_tables: HashSet<TableId>,
    drag_state: Option<DiagramDrag>,
    search_input: Entity<InputState>,
    search_matches: Vec<TableId>,
    search_cursor: usize,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl DiagramPanel {
    /// Builds the panel state, leases the connection and starts or waits for the diagram load.
    pub fn new(
        profile: ConnectionProfile,
        connections: Entity<ConnectionManager>,
        database: Option<String>,
        scope: DiagramScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter / jump to table...")
                .clean_on_escape()
        });
        let focus_handle = cx.focus_handle();
        let id = profile.id;
        let mut this = Self {
            profile,
            connections: connections.clone(),
            database,
            scope,
            load_state: DiagramLoadState::Loading,
            generation: 0,
            load_in_flight: false,
            load_task: None,
            missing: false,
            leased: true,
            positions: HashMap::new(),
            viewport: Viewport::default(),
            pending_fit: true,
            canvas_bounds: Rc::new(Cell::new(Bounds::default())),
            selected_table: None,
            hovered_edge: None,
            selected_edge: None,
            expanded_tables: HashSet::new(),
            drag_state: None,
            search_input: search_input.clone(),
            search_matches: Vec::new(),
            search_cursor: 0,
            focus_handle,
            _subscriptions: Vec::new(),
        };

        let search_subscription = cx.subscribe_in(
            &search_input,
            window,
            |this, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => this.rebuild_search_matches(cx),
                InputEvent::PressEnter {
                    secondary: false, ..
                } => {
                    this.advance_search(cx);
                    cx.stop_propagation();
                }
                InputEvent::PressEnter { .. } | InputEvent::Focus | InputEvent::Blur => {}
            },
        );
        this._subscriptions.push(search_subscription);

        let connection_subscription = cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, _window, cx| {
                if let ConnectionEvent::StateChanged(id) = event
                    && *id == this.profile.id
                {
                    this.on_connection_changed(cx);
                }
            },
        );
        this._subscriptions.push(connection_subscription);

        connections.update(cx, |manager, _| manager.add_lease(id));
        this.connect(cx);
        this
    }

    /// The profile this diagram is bound to.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// The database this diagram targets, when it was given one.
    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// The scope this diagram was loaded for.
    pub fn scope(&self) -> &DiagramScope {
        &self.scope
    }

    /// Current load state.
    pub fn load_state(&self) -> &DiagramLoadState {
        &self.load_state
    }

    /// Current table positions in world coordinates.
    pub fn positions(&self) -> &HashMap<TableId, (f32, f32)> {
        &self.positions
    }

    /// Current viewport transform.
    pub fn viewport(&self) -> Viewport {
        self.viewport
    }

    /// Currently selected table, if any.
    pub fn selected_table(&self) -> Option<&TableId> {
        self.selected_table.as_ref()
    }

    /// Currently hovered relation index, if any.
    pub fn hovered_edge(&self) -> Option<usize> {
        self.hovered_edge
    }

    /// Currently selected relation index, if any.
    pub fn selected_edge(&self) -> Option<usize> {
        self.selected_edge
    }

    /// Tables whose columns are currently expanded.
    pub fn expanded_tables(&self) -> &HashSet<TableId> {
        &self.expanded_tables
    }

    /// Search input state, exposed for keyboard-driven tests and callers.
    pub fn search_input(&self) -> &Entity<InputState> {
        &self.search_input
    }

    /// Tables matching the current search query, in sorted order.
    pub fn search_matches(&self) -> &[TableId] {
        &self.search_matches
    }

    /// Currently loaded schema, if ready.
    pub fn schema(&self) -> Option<Arc<DiagramSchema>> {
        match &self.load_state {
            DiagramLoadState::Ready(schema) => Some(schema.clone()),
            DiagramLoadState::Loading | DiagramLoadState::Error(_) => None,
        }
    }

    /// `schema.name` title of the diagram tab.
    pub fn diagram_title(&self) -> String {
        let label = match &self.scope {
            DiagramScope::Database => self
                .database
                .clone()
                .or_else(|| self.profile.database.clone())
                .unwrap_or_else(|| self.profile.name.clone()),
            DiagramScope::Schema(schema) => {
                if schema.trim().is_empty() {
                    self.database
                        .clone()
                        .or_else(|| self.profile.database.clone())
                        .unwrap_or_else(|| self.profile.name.clone())
                } else if let Some(database) = self
                    .database
                    .as_deref()
                    .filter(|database| !database.trim().is_empty())
                {
                    format!("{database}.{schema}")
                } else {
                    schema.clone()
                }
            }
            DiagramScope::Table(table) => table.to_string(),
            DiagramScope::Tables(ids) => {
                let mut ids = ids.clone();
                ids.sort();
                ids.dedup();
                match ids.as_slice() {
                    [] => self
                        .database
                        .clone()
                        .or_else(|| self.profile.database.clone())
                        .unwrap_or_else(|| self.profile.name.clone()),
                    [only] => only.to_string(),
                    [first, second] => format!("{first}, {second}"),
                    [first, rest @ ..] => format!("{first} +{}", rest.len()),
                }
            }
        };
        format!("diagram [{label}]")
    }

    /// Replaces the profile snapshot after an edit without reloading the diagram.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        let previous_title = self.diagram_title();
        self.profile = profile;
        self.missing = false;
        cx.notify();
        if previous_title != self.diagram_title() {
            cx.emit(DiagramPanelEvent::TitleChanged);
        }
    }

    /// Marks the panel as pointing at a profile that no longer exists.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.missing = true;
        cx.notify();
    }

    /// Focuses the diagram view so keyboard and canvas interactions receive events.
    pub fn focus_view(&self, window: &mut Window, cx: &mut App) {
        self.focus_handle.focus(window, cx);
    }

    /// Relations directly connected to `id` (self-references excluded), sorted by id.
    pub fn related_tables(&self, id: &TableId) -> Vec<TableId> {
        let DiagramLoadState::Ready(schema) = &self.load_state else {
            return Vec::new();
        };
        let mut related: Vec<TableId> = neighbors_in_schema(schema, id).into_iter().collect();
        related.sort();
        related
    }

    /// Selected table plus its 1-hop FK neighbors, when a table is selected.
    pub fn highlighted_tables(&self) -> Option<HashSet<TableId>> {
        let DiagramLoadState::Ready(schema) = &self.load_state else {
            return None;
        };
        let selected = self.selected_table.as_ref()?;
        let mut highlighted = neighbors_in_schema(schema, selected);
        highlighted.insert(selected.clone());
        Some(highlighted)
    }

    fn connect(&mut self, cx: &mut Context<Self>) {
        self.ensure_connection(cx);
        self.start_or_wait(cx);
    }

    fn ensure_connection(&mut self, cx: &mut Context<Self>) {
        if self.missing {
            return;
        }
        let id = self.profile.id;
        let database = self.database.clone();
        self.connections.update(cx, |manager, cx| match database {
            Some(database) => manager.ensure_database_connected(id, database, cx),
            None => manager.ensure_connected(id, cx),
        });
    }

    fn session_status(&self, cx: &App) -> ConnectionStatus {
        let manager = self.connections.read(cx);
        match self.database.as_deref() {
            Some(database) => manager.database_status(self.profile.id, database),
            None => manager.status(self.profile.id),
        }
    }

    fn on_connection_changed(&mut self, cx: &mut Context<Self>) {
        if self.missing {
            return;
        }
        match self.session_status(cx) {
            ConnectionStatus::Ready => {
                if !matches!(self.load_state, DiagramLoadState::Ready(_)) {
                    self.start_or_wait(cx);
                }
            }
            ConnectionStatus::Failed(message) => {
                if !self.load_in_flight && !matches!(self.load_state, DiagramLoadState::Ready(_)) {
                    self.load_state = DiagramLoadState::Error(message);
                }
            }
            ConnectionStatus::Connecting | ConnectionStatus::Idle => {}
        }
        cx.notify();
    }

    fn start_or_wait(&mut self, cx: &mut Context<Self>) {
        if self.missing
            || self.load_in_flight
            || matches!(self.load_state, DiagramLoadState::Ready(_))
        {
            return;
        }
        let provider = self
            .connections
            .read(cx)
            .sql_for_database(self.profile.id, self.database.as_deref());
        if let Some(provider) = provider {
            self.load_diagram(provider, cx);
            return;
        }
        if let ConnectionStatus::Failed(message) = self.session_status(cx) {
            self.load_state = DiagramLoadState::Error(message);
            cx.notify();
        }
    }

    fn load_diagram(&mut self, provider: Arc<dyn SqlProvider>, cx: &mut Context<Self>) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.load_in_flight = true;
        self.load_state = DiagramLoadState::Loading;
        self.selected_table = None;
        self.hovered_edge = None;
        self.selected_edge = None;
        self.drag_state = None;
        cx.notify();

        let scope = self.scope.clone();
        let task = runtime::spawn_io(cx, async move { provider.load_diagram(scope).await });
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.load_in_flight = false;
                match result {
                    Ok(schema) => this.apply_schema(Arc::new(schema), cx),
                    Err(err) => {
                        this.load_state = DiagramLoadState::Error(err.to_string());
                        cx.notify();
                    }
                }
            });
        }));
    }

    fn apply_schema(&mut self, schema: Arc<DiagramSchema>, cx: &mut Context<Self>) {
        self.positions = layout_er_diagram(&schema, &self.expanded_tables);
        self.viewport = Viewport::default();
        self.pending_fit = true;
        self.selected_table = None;
        self.hovered_edge = None;
        self.selected_edge = None;
        self.drag_state = None;
        self.load_state = DiagramLoadState::Ready(schema);
        self.rebuild_search_matches(cx);
        cx.notify();
    }

    /// Reloads the diagram from the provider, reconnecting if needed.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.missing {
            return;
        }
        self.load_in_flight = false;
        self.load_state = DiagramLoadState::Loading;
        self.ensure_connection(cx);
        self.start_or_wait(cx);
        cx.notify();
    }

    fn rebuild_search_matches(&mut self, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().to_string();
        self.search_matches = match &self.load_state {
            DiagramLoadState::Ready(schema) => filter_tables(schema, &query),
            DiagramLoadState::Loading | DiagramLoadState::Error(_) => Vec::new(),
        };
        self.search_cursor = 0;
        cx.notify();
    }

    fn advance_search(&mut self, cx: &mut Context<Self>) {
        if self.search_matches.is_empty() {
            self.rebuild_search_matches(cx);
        }
        if self.search_matches.is_empty() {
            return;
        }
        let index = self.search_cursor % self.search_matches.len();
        let id = self.search_matches[index].clone();
        self.search_cursor = (index + 1) % self.search_matches.len();
        self.selected_edge = None;
        self.selected_table = Some(id.clone());
        if let DiagramLoadState::Ready(schema) = &self.load_state {
            let schema = schema.clone();
            let world_center = self
                .positions
                .get(&id)
                .map(|&(x, y)| {
                    let expanded = self.expanded_tables.contains(&id);
                    let height = card_height(
                        table_by_id(&schema, &id)
                            .map(|table| table.columns.len())
                            .unwrap_or(0),
                        expanded,
                    );
                    (x + ER_CARD_W * 0.5, y + height * 0.5)
                })
                .unwrap_or((0.0, 0.0));
            let bounds = self.canvas_bounds.get();
            let view_w = bounds.size.width.as_f32();
            let view_h = bounds.size.height.as_f32();
            if view_w > 0.0 && view_h > 0.0 {
                self.viewport
                    .center_on(world_center.0, world_center.1, view_w, view_h);
                self.pending_fit = false;
            }
        }
        cx.notify();
    }

    fn toggle_expanded(&mut self, id: TableId, cx: &mut Context<Self>) {
        let was_expanded = self.expanded_tables.contains(&id);
        if was_expanded {
            self.expanded_tables.remove(&id);
        } else {
            self.expanded_tables.insert(id.clone());
        }
        let shift = self.schema().and_then(|schema| {
            let columns = table_by_id(&schema, &id)?.columns.len();
            let position = *self.positions.get(&id)?;
            let old_height = card_height(columns, was_expanded);
            let new_height = card_height(columns, !was_expanded);
            Some((position, new_height - old_height))
        });
        if let Some(((anchor_x, anchor_y), delta)) = shift
            && delta != 0.0
        {
            for (other_id, position) in &mut self.positions {
                if *other_id == id {
                    continue;
                }
                let same_column =
                    position.0 < anchor_x + ER_CARD_W && position.0 + ER_CARD_W > anchor_x;
                if same_column && position.1 > anchor_y {
                    position.1 += delta;
                }
            }
        }
        cx.notify();
    }

    fn apply_fit(&mut self, bounds: Bounds<Pixels>, schema: &DiagramSchema) {
        let view_w = bounds.size.width.as_f32();
        let view_h = bounds.size.height.as_f32();
        if view_w > 0.0 && view_h > 0.0 {
            if let Some((min_x, min_y, max_x, max_y)) =
                content_bounds(schema, &self.positions, &self.expanded_tables)
            {
                self.viewport.fit(
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                    view_w,
                    view_h,
                    DIAGRAM_FIT_PADDING,
                );
            }
            self.pending_fit = false;
        }
    }

    fn fit_to_canvas(&mut self, cx: &mut Context<Self>) {
        let bounds = self.canvas_bounds.get();
        if let DiagramLoadState::Ready(schema) = &self.load_state {
            let schema = schema.clone();
            self.apply_fit(bounds, &schema);
        }
        cx.notify();
    }

    fn zoom_at_center(&mut self, factor: f32, cx: &mut Context<Self>) {
        let bounds = self.canvas_bounds.get();
        let center_x = bounds.size.width.as_f32() * 0.5;
        let center_y = bounds.size.height.as_f32() * 0.5;
        self.viewport.zoom_at(center_x, center_y, factor);
        self.pending_fit = false;
        cx.notify();
    }

    fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        let zoom = if self.viewport.zoom.is_finite() && self.viewport.zoom > 0.0 {
            self.viewport.zoom
        } else {
            1.0
        };
        self.zoom_at_center(1.0 / zoom, cx);
    }

    fn select_table_at(&mut self, id: TableId, cx: &mut Context<Self>) {
        self.selected_table = Some(id);
        self.selected_edge = None;
        cx.notify();
    }

    fn render_toolbar(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let zoom = if self.viewport.zoom.is_finite() && self.viewport.zoom > 0.0 {
            self.viewport.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
        let percent_label = format!("{:.0}%", zoom * 100.0);
        let entity = cx.entity().downgrade();
        let toolbar_bg = self
            .profile
            .color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.45));

        let search = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .min_w_0()
            .child(
                Icon::from(Lucide::Search)
                    .xsmall()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .id("diagram-search")
                    .debug_selector(|| "diagram-search".to_string())
                    .child(Input::new(&self.search_input).small().w(px(190.))),
            );

        let out_entity = entity.clone();
        let reset_entity = entity.clone();
        let in_entity = entity.clone();
        let fit_entity = entity.clone();
        let zoom_controls = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(2.))
            .child(zoom_control_button(
                "diagram-zoom-out",
                "−".to_string(),
                24.0,
                theme,
                move |_, _, cx| {
                    let _ = out_entity.update(cx, |this, cx| {
                        this.zoom_at_center(1.0 / DIAGRAM_ZOOM_STEP, cx);
                    });
                },
            ))
            .child(zoom_control_button(
                "diagram-zoom-reset",
                percent_label,
                44.0,
                theme,
                move |_, _, cx| {
                    let _ = reset_entity.update(cx, |this, cx| this.reset_zoom(cx));
                },
            ))
            .child(zoom_control_button(
                "diagram-zoom-in",
                "+".to_string(),
                24.0,
                theme,
                move |_, _, cx| {
                    let _ = in_entity.update(cx, |this, cx| {
                        this.zoom_at_center(DIAGRAM_ZOOM_STEP, cx);
                    });
                },
            ))
            .child(zoom_control_button(
                "diagram-zoom-fit",
                "Fit".to_string(),
                32.0,
                theme,
                move |_, _, cx| {
                    let _ = fit_entity.update(cx, |this, cx| this.fit_to_canvas(cx));
                },
            ))
            .child(
                Button::new("diagram-refresh")
                    .ghost()
                    .xsmall()
                    .debug_selector(|| "diagram-refresh".to_string())
                    .icon(Icon::from(Lucide::RefreshCw).xsmall())
                    .label("Refresh")
                    .tooltip("Reload diagram")
                    .accessibility_label("Reload diagram")
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
            );

        let scope_badge = div()
            .id("diagram-scope")
            .debug_selector(|| "diagram-scope".to_string())
            .flex_shrink_0()
            .h(px(18.))
            .px(px(6.))
            .flex()
            .items_center()
            .rounded_full()
            .bg(theme.secondary.opacity(0.7))
            .border_1()
            .border_color(theme.border)
            .text_xs()
            .font_medium()
            .text_color(theme.muted_foreground)
            .child(scope_badge_text(&self.scope));

        let mut summary = h_flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .child(scope_badge);
        if let DiagramLoadState::Ready(schema) = &self.load_state {
            summary = summary.child(
                div()
                    .id("diagram-counts")
                    .debug_selector(|| "diagram-counts".to_string())
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(counts_label(schema)),
            );
            if schema.truncated {
                summary = summary.child(
                    h_flex()
                        .id("diagram-truncated")
                        .debug_selector(|| "diagram-truncated".to_string())
                        .flex_shrink_0()
                        .items_center()
                        .gap_1()
                        .h(px(18.))
                        .px(px(6.))
                        .rounded_full()
                        .bg(theme.warning.opacity(0.12))
                        .border_1()
                        .border_color(theme.warning.opacity(0.35))
                        .text_xs()
                        .text_color(theme.warning)
                        .child(Icon::from(Lucide::TriangleAlert).xsmall())
                        .child(format!("Showing first {MAX_DIAGRAM_TABLES} tables")),
                );
            }
        }

        h_flex()
            .id("diagram-toolbar")
            .debug_selector(|| "diagram-toolbar".to_string())
            .h(TOOLBAR_HEIGHT)
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .justify_between()
            .items_center()
            .gap_2()
            .px_2()
            .bg(toolbar_bg)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .min_w_0()
                    .flex_1()
                    .items_center()
                    .gap_2()
                    .child(search)
                    .child(zoom_controls),
            )
            .child(summary)
            .into_any_element()
    }

    fn render_body(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        match self.load_state.clone() {
            DiagramLoadState::Loading => v_flex()
                .id("diagram-loading")
                .debug_selector(|| "diagram-loading".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Spinner::new().small().color(theme.muted_foreground))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Loading diagram…"),
                )
                .into_any_element(),
            DiagramLoadState::Error(message) => v_flex()
                .id("diagram-error")
                .debug_selector(|| "diagram-error".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .child(
                    Icon::from(Lucide::TriangleAlert)
                        .large()
                        .text_color(theme.danger),
                )
                .child(
                    div()
                        .max_w(px(460.))
                        .text_sm()
                        .text_center()
                        .text_color(theme.foreground)
                        .child(format!("Could not load diagram: {message}")),
                )
                .child(
                    Button::new("diagram-retry")
                        .small()
                        .debug_selector(|| "diagram-retry".to_string())
                        .icon(Icon::from(Lucide::RefreshCw).small())
                        .label("Retry")
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
                .into_any_element(),
            DiagramLoadState::Ready(schema) => self.render_canvas(schema, theme, cx),
        }
    }

    fn render_canvas(
        &mut self,
        schema: Arc<DiagramSchema>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let cached_bounds = self.canvas_bounds.get();
        if self.pending_fit
            && cached_bounds.size.width > px(0.0)
            && cached_bounds.size.height > px(0.0)
        {
            self.apply_fit(cached_bounds, &schema);
        }

        if schema.tables.is_empty() && schema.relations.is_empty() {
            return v_flex()
                .id("diagram-empty")
                .debug_selector(|| "diagram-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("No tables in this diagram scope."),
                )
                .into_any_element();
        }

        let viewport = self.viewport;
        let zoom = if viewport.zoom.is_finite() && viewport.zoom > 0.0 {
            viewport.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
        let canvas_bounds = self.canvas_bounds.get();
        let have_canvas_size =
            canvas_bounds.size.width > px(0.0) && canvas_bounds.size.height > px(0.0);
        let view_w = canvas_bounds.size.width.as_f32();
        let view_h = canvas_bounds.size.height.as_f32();

        let entity = cx.entity().downgrade();
        let focus_handle = self.focus_handle.clone();
        let selected_table = self.selected_table.clone();
        let hovered_edge = self.hovered_edge;
        let selected_edge = self.selected_edge;
        let highlighted = self.highlighted_tables();
        let show_schema = schema
            .tables
            .iter()
            .map(|table| table.id.schema.as_str())
            .collect::<HashSet<_>>()
            .len()
            > 1;

        let mut sorted_tables: Vec<&DiagramTable> = schema.tables.iter().collect();
        sorted_tables.sort_by(|left, right| left.id.cmp(&right.id));

        // Edge label pill for the selected or hovered edge.
        let labelled_edge = selected_edge.or(hovered_edge);
        let edge_label = labelled_edge.and_then(|edge_index| {
            let relation = schema.relations.get(edge_index)?;
            let route = relation_route(&schema, &self.positions, &self.expanded_tables, relation)?;
            let midpoint = polyline_midpoint(&route)?;
            let (screen_x, screen_y) = viewport.to_screen(midpoint.0, midpoint.1);
            let label = relation_label(relation);
            let selector = format!("diagram-edge-label-{edge_index}");
            Some((edge_index, screen_x, screen_y, label, selector))
        });

        // Paint data captured from the entity state at render time.
        let paint_schema = schema.clone();
        let paint_positions = self.positions.clone();
        let paint_expanded = self.expanded_tables.clone();
        let paint_selected_table = selected_table.clone();
        let paint_hovered_edge = hovered_edge;
        let paint_selected_edge = selected_edge;
        let paint_dot_color = theme.muted_foreground.opacity(0.20);
        let base_edge_color = theme.muted_foreground.opacity(0.55);
        let dim_edge_color = theme.muted_foreground.opacity(0.20);
        let highlight_edge_color = theme.primary;
        let bounds_cell = self.canvas_bounds.clone();
        let pending_fit = self.pending_fit;
        let dragging = self.drag_state.is_some();
        let fallback_viewport = self.viewport;
        let prepaint_entity = entity.clone();
        let paint_entity = entity.clone();
        let canvas_element = canvas(
            move |bounds, window, cx| {
                let previous_bounds = bounds_cell.get();
                let bounds_changed =
                    previous_bounds.origin != bounds.origin || previous_bounds.size != bounds.size;
                bounds_cell.set(bounds);
                let mut fit_applied = false;
                if pending_fit {
                    let _ = prepaint_entity.update(cx, |this, _| {
                        if this.pending_fit {
                            if let DiagramLoadState::Ready(schema) = &this.load_state {
                                let schema = schema.clone();
                                this.apply_fit(bounds, &schema);
                            }
                            fit_applied = !this.pending_fit;
                        }
                    });
                }
                if bounds_changed || fit_applied {
                    // GPUI drops `cx.notify()` while the draw phase is active, so request a
                    // follow-up frame explicitly. The bounds/transition guards stop this from
                    // scheduling another frame once the fitted viewport has been painted.
                    let repaint_entity = prepaint_entity.clone();
                    window.on_next_frame(move |_, cx| {
                        let _ = repaint_entity.update(cx, |_, cx| cx.notify());
                    });
                }
                let viewport = prepaint_entity
                    .read_with(cx, |this, _| this.viewport)
                    .unwrap_or(fallback_viewport);
                DiagramPrepaint { bounds, viewport }
            },
            move |_bounds, prepaint, window, _cx| {
                paint_dot_grid(prepaint.bounds, &prepaint.viewport, paint_dot_color, window);

                let viewport = prepaint.viewport;
                let zoom = if viewport.zoom.is_finite() && viewport.zoom > 0.0 {
                    viewport.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
                } else {
                    1.0
                };
                for (edge_index, relation) in paint_schema.relations.iter().enumerate() {
                    let Some(route) =
                        relation_route(&paint_schema, &paint_positions, &paint_expanded, relation)
                    else {
                        continue;
                    };
                    let screen_points: Vec<Point<Pixels>> = route
                        .iter()
                        .map(|&(x, y)| world_to_screen(prepaint.bounds, &viewport, (x, y)))
                        .collect();
                    if screen_points.len() < 2 {
                        continue;
                    }
                    let emphasized = paint_selected_edge == Some(edge_index)
                        || paint_hovered_edge == Some(edge_index);
                    let touches_selected = paint_selected_table.as_ref().is_some_and(|selected| {
                        relation.from_table == *selected || relation.to_table == *selected
                    });
                    let (base_width, color) = if emphasized {
                        (2.4, highlight_edge_color)
                    } else if paint_selected_table.is_some() {
                        if touches_selected {
                            (2.2, highlight_edge_color)
                        } else {
                            (1.0, dim_edge_color)
                        }
                    } else {
                        (1.2, base_edge_color)
                    };
                    let width = (base_width * zoom).clamp(0.8, 4.0);
                    paint_orthogonal_edge(&screen_points, width, color, window);
                    let marker_width = (1.3 * zoom).clamp(0.8, 2.4);
                    let marker_size = (9.0 * zoom).clamp(5.0, 14.0);
                    let bar_length = (12.0 * zoom).clamp(7.0, 18.0);
                    if let [first, second, ..] = screen_points.as_slice() {
                        paint_crows_foot(*first, *second, marker_size, marker_width, color, window);
                    }
                    if let Some((last, rest)) = screen_points.split_last()
                        && let Some(previous) = rest.last()
                    {
                        paint_single_bar(*last, *previous, bar_length, marker_width, color, window);
                    }
                }

                if dragging {
                    let move_entity = paint_entity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                        if !phase.capture() {
                            return;
                        }
                        let mut consumed = false;
                        let pressed = event.pressed_button == Some(MouseButton::Left);
                        let _ = move_entity.update(cx, |this, cx| {
                            if this.drag_state.is_none() {
                                return;
                            }
                            consumed = true;
                            if !pressed {
                                this.drag_state = None;
                                cx.notify();
                                return;
                            }
                            let event_x = event.position.x.as_f32();
                            let event_y = event.position.y.as_f32();
                            match this.drag_state.clone() {
                                Some(DiagramDrag::Pan { last_x, last_y }) => {
                                    let dx = event_x - last_x;
                                    let dy = event_y - last_y;
                                    this.drag_state = Some(DiagramDrag::Pan {
                                        last_x: event_x,
                                        last_y: event_y,
                                    });
                                    this.viewport.pan_x += dx;
                                    this.viewport.pan_y += dy;
                                    this.pending_fit = false;
                                }
                                Some(DiagramDrag::MoveTable { id, last_x, last_y }) => {
                                    let dx = event_x - last_x;
                                    let dy = event_y - last_y;
                                    this.drag_state = Some(DiagramDrag::MoveTable {
                                        id: id.clone(),
                                        last_x: event_x,
                                        last_y: event_y,
                                    });
                                    let zoom = this.viewport.zoom;
                                    let zoom = if zoom.is_finite() && zoom > 0.0 {
                                        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
                                    } else {
                                        1.0
                                    };
                                    if let Some(position) = this.positions.get_mut(&id) {
                                        position.0 += dx / zoom;
                                        position.1 += dy / zoom;
                                    }
                                    this.selected_table = Some(id);
                                    this.selected_edge = None;
                                    this.pending_fit = false;
                                }
                                None => {}
                            }
                            cx.notify();
                        });
                        if consumed {
                            cx.stop_propagation();
                        }
                    });

                    let up_entity = paint_entity;
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                        if !phase.capture() || event.button != MouseButton::Left {
                            return;
                        }
                        let mut consumed = false;
                        let _ = up_entity.update(cx, |this, cx| {
                            if this.drag_state.take().is_some() {
                                consumed = true;
                                cx.notify();
                            }
                        });
                        if consumed {
                            cx.stop_propagation();
                        }
                    });
                }
            },
        );

        let mut paint_order: Vec<usize> = (0..sorted_tables.len()).collect();
        paint_order.sort_by_key(|&index| {
            let table_id = &sorted_tables[index].id;
            let prominent = selected_table.as_ref() == Some(table_id)
                || self.expanded_tables.contains(table_id);
            u8::from(prominent)
        });

        let mut cards: Vec<AnyElement> = Vec::new();
        for index in paint_order {
            let table = sorted_tables[index];
            let Some(&(world_x, world_y)) = self.positions.get(&table.id) else {
                continue;
            };
            let expanded = self.expanded_tables.contains(&table.id);
            let height = card_height(table.columns.len(), expanded);
            let (screen_x, screen_y) = viewport.to_screen(world_x, world_y);
            let card_w = ER_CARD_W * zoom;
            let card_h = height * zoom;
            if have_canvas_size
                && (screen_x + card_w < 0.0
                    || screen_x > view_w
                    || screen_y + card_h < 0.0
                    || screen_y > view_h)
            {
                continue;
            }
            let opacity = match &highlighted {
                Some(highlighted) if !highlighted.contains(&table.id) => 0.32,
                _ => 1.0,
            };
            let is_selected = selected_table.as_ref() == Some(&table.id);
            cards.push(self.render_card(
                index,
                table,
                expanded,
                screen_x,
                screen_y,
                card_w,
                card_h,
                is_selected,
                opacity,
                show_schema,
                zoom,
                theme,
                entity.clone(),
                focus_handle.clone(),
                cx,
            ));
        }

        let dot_grid_bg = theme.background;
        let mut container = div()
            .id("diagram-canvas")
            .test_support()
            .debug_selector(|| "diagram-canvas".to_string())
            .relative()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(dot_grid_bg)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus_handle.focus(window, cx);
                    let bounds = this.canvas_bounds.get();
                    let local_x = (event.position.x - bounds.origin.x).as_f32();
                    let local_y = (event.position.y - bounds.origin.y).as_f32();
                    let hit = match &this.load_state {
                        DiagramLoadState::Ready(schema) => hit_test_edge(
                            schema,
                            &this.positions,
                            &this.expanded_tables,
                            &this.viewport,
                            local_x,
                            local_y,
                        ),
                        DiagramLoadState::Loading | DiagramLoadState::Error(_) => None,
                    };
                    if let Some(edge_index) = hit {
                        this.selected_edge = Some(edge_index);
                        this.selected_table = None;
                        this.drag_state = None;
                        cx.notify();
                        return;
                    }
                    this.selected_edge = None;
                    this.selected_table = None;
                    this.drag_state = Some(DiagramDrag::Pan {
                        last_x: event.position.x.as_f32(),
                        last_y: event.position.y.as_f32(),
                    });
                    this.pending_fit = false;
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                if this.drag_state.is_some() {
                    return;
                }
                let bounds = this.canvas_bounds.get();
                let local_x = (event.position.x - bounds.origin.x).as_f32();
                let local_y = (event.position.y - bounds.origin.y).as_f32();
                let hit = match &this.load_state {
                    DiagramLoadState::Ready(schema) => hit_test_edge(
                        schema,
                        &this.positions,
                        &this.expanded_tables,
                        &this.viewport,
                        local_x,
                        local_y,
                    ),
                    DiagramLoadState::Loading | DiagramLoadState::Error(_) => None,
                };
                if this.hovered_edge != hit {
                    this.hovered_edge = hit;
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                let bounds = this.canvas_bounds.get();
                let delta = event.delta.pixel_delta(window.line_height());
                let dx = delta.x.as_f32();
                let dy = delta.y.as_f32();
                if dx == 0.0 && dy == 0.0 {
                    return;
                }
                if event.modifiers.control || event.modifiers.secondary(cx) {
                    let cursor_x = (event.position.x - bounds.origin.x).as_f32();
                    let cursor_y = (event.position.y - bounds.origin.y).as_f32();
                    let dominant = if dy != 0.0 { dy } else { dx };
                    let factor = (dominant * 0.0025).exp().clamp(0.5, 2.0);
                    this.viewport.zoom_at(cursor_x, cursor_y, factor);
                } else {
                    this.viewport.pan_x += dx;
                    this.viewport.pan_y += dy;
                }
                this.pending_fit = false;
                cx.stop_propagation();
                cx.notify();
            }))
            .child(canvas_element.size_full());

        if let Some((edge_index, screen_x, screen_y, label, selector)) = edge_label {
            container = container.child(
                div()
                    .id(("diagram-edge-label", edge_index))
                    .test_support()
                    .debug_selector(move || selector.clone())
                    .absolute()
                    .left(px(screen_x + 6.0))
                    .top(px(screen_y - 10.0))
                    .h(px(18.))
                    .px(px(6.))
                    .flex()
                    .items_center()
                    .rounded(px(4.))
                    .bg(theme.popover)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.foreground)
                    .whitespace_nowrap()
                    .child(label),
            );
        }

        for card in cards {
            container = container.child(card);
        }

        container.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_card(
        &self,
        index: usize,
        table: &DiagramTable,
        expanded: bool,
        screen_x: f32,
        screen_y: f32,
        card_w: f32,
        card_h: f32,
        is_selected: bool,
        opacity: f32,
        show_schema: bool,
        zoom: f32,
        theme: &Theme,
        entity: WeakEntity<DiagramPanel>,
        focus_handle: FocusHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let table_id = table.id.clone();
        let card_bg = if is_selected {
            theme.list_active
        } else {
            theme.popover
        };
        let border_color = if is_selected {
            theme.primary
        } else {
            theme.border
        };
        let border_width = px(if is_selected {
            (2.0 * zoom).max(1.0)
        } else {
            (1.0 * zoom).max(1.0)
        });
        let header_text_size = px((11.5 * zoom).max(1.0));
        let row_text_size = px((10.5 * zoom).max(1.0));
        let icon_size = px(11.0 * zoom);

        let mut header_title = h_flex()
            .min_w_0()
            .flex_1()
            .items_center()
            .gap_0()
            .overflow_hidden();
        if show_schema && !table.id.schema.trim().is_empty() {
            header_title = header_title
                .child(
                    div()
                        .flex_shrink_1()
                        .min_w_0()
                        .truncate()
                        .whitespace_nowrap()
                        .text_size(header_text_size)
                        .text_color(theme.muted_foreground)
                        .child(format!("{}.", table.id.schema)),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .whitespace_nowrap()
                        .text_size(header_text_size)
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(table.id.name.clone()),
                );
        } else {
            header_title = header_title.child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .whitespace_nowrap()
                    .text_size(header_text_size)
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(table.id.name.clone()),
            );
        }

        let mut header = h_flex()
            .w_full()
            .h(px(ER_HEADER_H * zoom))
            .flex_shrink_0()
            .min_w_0()
            .items_center()
            .gap(px((4.0 * zoom).max(1.0)))
            .px(px((7.0 * zoom).max(2.0)))
            .bg(if is_selected {
                theme.primary.opacity(0.14)
            } else {
                theme.secondary.opacity(0.55)
            })
            .border_b_1()
            .border_color(theme.border.opacity(0.7))
            .child(
                Icon::from(Lucide::Table)
                    .with_size(icon_size)
                    .flex_shrink_0()
                    .text_color(if is_selected {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    }),
            )
            .child(header_title);
        if expanded && table.columns.len() > ER_COLLAPSED_COLS {
            let toggle_id = table_id.clone();
            let selector = format!("diagram-more-{index}");
            header = header.child(
                h_flex()
                    .id(("diagram-more", index))
                    .test_support()
                    .debug_selector(move || selector.clone())
                    .flex_shrink_0()
                    .h(px((14.0 * zoom).max(4.0)))
                    .px(px((4.0 * zoom).max(1.0)))
                    .items_center()
                    .rounded(px((3.0 * zoom).max(1.0)))
                    .text_size(px((8.5 * zoom).max(1.0)))
                    .font_medium()
                    .text_color(theme.primary)
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.secondary.opacity(0.6)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_expanded(toggle_id.clone(), cx);
                    }))
                    .child("Show less"),
            );
        }

        let visible_columns = ordered_visible_columns(table, expanded);
        let hidden_count = table.columns.len().saturating_sub(visible_columns.len());
        let show_types = zoom >= 0.55;

        let mut rows = v_flex().w_full().min_w_0().flex_shrink_0();
        for column in visible_columns {
            let mut row = h_flex()
                .w_full()
                .h(px(ER_ROW_H * zoom))
                .flex_shrink_0()
                .min_w_0()
                .items_center()
                .gap(px((4.0 * zoom).max(1.0)))
                .px(px((7.0 * zoom).max(2.0)))
                .text_size(row_text_size);
            if column.is_pk {
                row = row.child(column_badge("PK", theme.warning, zoom, theme));
            }
            if column.is_fk {
                row = row.child(column_badge("FK", theme.primary, zoom, theme));
            }
            row = row.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_color(theme.foreground.opacity(0.92))
                    .child(column.name.clone()),
            );
            if show_types && !column.sql_type.trim().is_empty() {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(84.0 * zoom))
                        .truncate()
                        .whitespace_nowrap()
                        .text_color(theme.muted_foreground)
                        .child(column.sql_type.clone()),
                );
            }
            rows = rows.child(row);
        }

        if !expanded && table.columns.len() > ER_COLLAPSED_COLS {
            let toggle_id = table_id.clone();
            let selector = format!("diagram-more-{index}");
            rows = rows.child(
                h_flex()
                    .id(("diagram-more", index))
                    .test_support()
                    .debug_selector(move || selector.clone())
                    .w_full()
                    .h(px(ER_ROW_H * zoom))
                    .flex_shrink_0()
                    .items_center()
                    .px(px((7.0 * zoom).max(2.0)))
                    .text_size(row_text_size)
                    .font_medium()
                    .text_color(theme.primary)
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.secondary.opacity(0.45)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_expanded(toggle_id.clone(), cx);
                    }))
                    .child(format!("+{hidden_count} more")),
            );
        }

        let drag_id = table_id.clone();
        let click_id = table_id.clone();
        let select_entity = entity;
        let drag_focus = focus_handle.clone();
        let click_focus = focus_handle;
        let border_overlay = div()
            .absolute()
            .inset_0()
            .rounded(px(CARD_RADIUS * zoom))
            .border(border_width)
            .border_color(border_color);
        div()
            .id(("diagram-card", index))
            .test_support()
            .debug_selector(move || format!("diagram-card-{index}"))
            .absolute()
            .left(px(screen_x))
            .top(px(screen_y))
            .w(px(card_w))
            .h(px(card_h))
            .min_w_0()
            .overflow_hidden()
            .rounded(px(CARD_RADIUS * zoom))
            .bg(card_bg)
            .opacity(opacity)
            .flex()
            .flex_col()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    drag_focus.focus(window, cx);
                    this.selected_table = Some(drag_id.clone());
                    this.selected_edge = None;
                    this.drag_state = Some(DiagramDrag::MoveTable {
                        id: drag_id.clone(),
                        last_x: event.position.x.as_f32(),
                        last_y: event.position.y.as_f32(),
                    });
                    this.pending_fit = false;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_click(move |_, window, cx| {
                let _ = select_entity.update(cx, |this, cx| {
                    click_focus.focus(window, cx);
                    this.select_table_at(click_id.clone(), cx);
                });
            })
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .size_full()
                    .child(header)
                    .child(rows),
            )
            .child(border_overlay)
            .into_any_element()
    }
}

impl Focusable for DiagramPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for DiagramPanel {}
impl EventEmitter<DiagramPanelEvent> for DiagramPanel {}

impl BasePanel for DiagramPanel {
    fn panel_name(&self) -> &'static str {
        "DiagramPanel"
    }

    fn closable(&self, _: &App) -> bool {
        true
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.leased {
            self.leased = false;
            let id = self.profile.id;
            self.connections
                .update(cx, |manager, _| manager.release_lease(id));
        }
        cx.emit(DiagramPanelEvent::Closed(self.profile.id));
    }
}

impl DockPanel for DiagramPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.diagram_title()))
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let title = self.diagram_title();
        let prod = self.profile.environment == Environment::Prod;
        h_flex()
            .gap_2()
            .items_center()
            .min_w_0()
            .when(prod, |this| {
                this.child(
                    div()
                        .size(px(8.))
                        .rounded_full()
                        .bg(theme.danger)
                        .flex_shrink_0(),
                )
            })
            .when_some(self.profile.color, |this, color| {
                this.child(connection_color::swatch(color, theme.is_dark()))
            })
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .child(div().min_w_0().truncate().child(title))
    }

    fn title_style(&self, cx: &App) -> Option<TitleStyle> {
        let theme = cx.theme();
        (self.profile.environment == Environment::Prod).then_some(TitleStyle {
            background: theme.danger,
            foreground: theme.danger_foreground,
        })
    }
}

impl Render for DiagramPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(&theme, cx);
        let body = self.render_body(&theme, cx);
        let mut root = v_flex()
            .id("diagram-panel")
            .debug_selector(|| "diagram-panel".to_string())
            .key_context("DiagramPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(toolbar);

        if self.missing {
            root = root.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .border_b_1()
                    .border_color(theme.danger.opacity(0.4))
                    .text_sm()
                    .text_color(theme.danger)
                    .child("This connection profile was deleted."),
            );
        }

        root.child(
            div()
                .id("diagram-body")
                .debug_selector(|| "diagram-body".to_string())
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .overflow_hidden()
                .child(body),
        )
    }
}

fn scope_badge_text(scope: &DiagramScope) -> &'static str {
    match scope {
        DiagramScope::Database => "db",
        DiagramScope::Schema(_) => "schema",
        DiagramScope::Table(_) => "table",
        DiagramScope::Tables(_) => "selection",
    }
}

fn counts_label(schema: &DiagramSchema) -> String {
    let table_word = if schema.tables.len() == 1 {
        "table"
    } else {
        "tables"
    };
    let relation_word = if schema.relations.len() == 1 {
        "relation"
    } else {
        "relations"
    };
    format!(
        "{} {table_word} · {} {relation_word}",
        schema.tables.len(),
        schema.relations.len()
    )
}

fn filter_tables(schema: &DiagramSchema, query: &str) -> Vec<TableId> {
    let mut ids: Vec<TableId> = schema.tables.iter().map(|table| table.id.clone()).collect();
    ids.sort();
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return ids;
    }
    ids.retain(|id| {
        id.name.to_lowercase().contains(&query)
            || id.schema.to_lowercase().contains(&query)
            || id.to_string().to_lowercase().contains(&query)
    });
    ids
}

fn neighbors_in_schema(schema: &DiagramSchema, id: &TableId) -> HashSet<TableId> {
    let mut neighbors = HashSet::new();
    for relation in &schema.relations {
        if relation.from_table == *id {
            neighbors.insert(relation.to_table.clone());
        }
        if relation.to_table == *id {
            neighbors.insert(relation.from_table.clone());
        }
    }
    neighbors.remove(id);
    neighbors
}

fn table_by_id<'a>(schema: &'a DiagramSchema, id: &TableId) -> Option<&'a DiagramTable> {
    schema.tables.iter().find(|table| table.id == *id)
}

/// Columns shown in a card, in display order.
///
/// Expanded cards show every column in definition order. Collapsed cards with more than
/// [`ER_COLLAPSED_COLS`] columns surface primary- and foreign-key columns first while preserving
/// their relative definition order, then fill the remaining slots in definition order.
fn ordered_visible_columns(table: &DiagramTable, expanded: bool) -> Vec<&DiagramColumn> {
    if expanded || table.columns.len() <= ER_COLLAPSED_COLS {
        return table.columns.iter().collect();
    }
    let mut columns: Vec<&DiagramColumn> = table
        .columns
        .iter()
        .filter(|column| column.is_pk || column.is_fk)
        .collect();
    columns.extend(
        table
            .columns
            .iter()
            .filter(|column| !(column.is_pk || column.is_fk)),
    );
    columns.truncate(ER_COLLAPSED_COLS);
    columns
}

fn column_anchor_y(table: &DiagramTable, expanded: bool, column: Option<&str>) -> f32 {
    if let Some(name) = column {
        let visible = ordered_visible_columns(table, expanded);
        if let Some(index) = visible
            .iter()
            .position(|column| column.name == name)
            .or_else(|| {
                visible
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
            })
        {
            return ER_HEADER_H + index as f32 * ER_ROW_H + ER_ROW_H * 0.5;
        }
    }
    ER_HEADER_H * 0.5
}

fn clamp_anchor_y(position_y: f32, table: &DiagramTable, expanded: bool, anchor_y: f32) -> f32 {
    let height = card_height(table.columns.len(), expanded);
    let max_anchor = (height - 4.0).max(4.0);
    position_y + anchor_y.clamp(4.0, max_anchor)
}

/// World-space orthogonal polyline for one FK relationship, starting on the referencing table
/// (crow's-foot side) and ending on the referenced table (single-bar side).
fn relation_route(
    schema: &DiagramSchema,
    positions: &HashMap<TableId, (f32, f32)>,
    expanded: &HashSet<TableId>,
    relation: &DiagramRelation,
) -> Option<Vec<(f32, f32)>> {
    let from_pos = *positions.get(&relation.from_table)?;
    let to_pos = *positions.get(&relation.to_table)?;
    let from_table = table_by_id(schema, &relation.from_table)?;
    let to_table = table_by_id(schema, &relation.to_table)?;
    let from_expanded = expanded.contains(&relation.from_table);
    let to_expanded = expanded.contains(&relation.to_table);
    let from_anchor_y = column_anchor_y(
        from_table,
        from_expanded,
        relation.from_columns.first().map(String::as_str),
    );
    let to_anchor_y = column_anchor_y(
        to_table,
        to_expanded,
        relation.to_columns.first().map(String::as_str),
    );

    if relation.from_table == relation.to_table {
        let height = card_height(from_table.columns.len(), from_expanded);
        let from_y = clamp_anchor_y(from_pos.1, from_table, from_expanded, from_anchor_y);
        let to_y = clamp_anchor_y(to_pos.1, from_table, to_expanded, to_anchor_y);
        let edge_x = from_pos.0 + ER_CARD_W;
        let loop_out = 38.0_f32;
        if (to_y - from_y).abs() < 8.0 {
            let card_bottom = from_pos.1 + height;
            let bend = if from_y + 16.0 <= card_bottom - 2.0 {
                16.0
            } else {
                -16.0
            };
            return Some(vec![
                (edge_x, from_y),
                (edge_x + loop_out, from_y),
                (edge_x + loop_out, from_y + bend),
                (edge_x + loop_out * 0.55, from_y + bend),
                (edge_x + loop_out * 0.55, to_y),
                (edge_x, to_y),
            ]);
        }
        return Some(vec![
            (edge_x, from_y),
            (edge_x + loop_out, from_y),
            (edge_x + loop_out, to_y),
            (edge_x, to_y),
        ]);
    }

    let from_y = clamp_anchor_y(from_pos.1, from_table, from_expanded, from_anchor_y);
    let to_y = clamp_anchor_y(to_pos.1, to_table, to_expanded, to_anchor_y);
    let (from_x, to_x, corridor_x) = if to_pos.0 >= from_pos.0 + ER_CARD_W {
        let from_x = from_pos.0 + ER_CARD_W;
        let to_x = to_pos.0;
        (from_x, to_x, (from_x + to_x) * 0.5)
    } else if from_pos.0 >= to_pos.0 + ER_CARD_W {
        let from_x = from_pos.0;
        let to_x = to_pos.0 + ER_CARD_W;
        (from_x, to_x, (from_x + to_x) * 0.5)
    } else {
        let right = (from_pos.0 + ER_CARD_W).max(to_pos.0 + ER_CARD_W);
        (from_pos.0 + ER_CARD_W, to_pos.0 + ER_CARD_W, right + 34.0)
    };
    Some(vec![
        (from_x, from_y),
        (corridor_x, from_y),
        (corridor_x, to_y),
        (to_x, to_y),
    ])
}

fn polyline_midpoint(points: &[(f32, f32)]) -> Option<(f32, f32)> {
    let first = *points.first()?;
    if points.len() < 2 {
        return Some(first);
    }
    let mut total_length = 0.0_f32;
    for segment in points.windows(2) {
        let dx = segment[1].0 - segment[0].0;
        let dy = segment[1].1 - segment[0].1;
        total_length += (dx * dx + dy * dy).sqrt();
    }
    if !total_length.is_finite() || total_length <= 0.0001 {
        return Some(first);
    }
    let mut remaining = total_length * 0.5;
    for segment in points.windows(2) {
        let dx = segment[1].0 - segment[0].0;
        let dy = segment[1].1 - segment[0].1;
        let length = (dx * dx + dy * dy).sqrt();
        if length <= 0.0001 {
            continue;
        }
        if remaining <= length {
            let t = (remaining / length).clamp(0.0, 1.0);
            return Some((segment[0].0 + dx * t, segment[0].1 + dy * t));
        }
        remaining -= length;
    }
    points.last().copied()
}

fn relation_label(relation: &DiagramRelation) -> String {
    let from = if relation.from_columns.is_empty() {
        relation.name.clone()
    } else {
        relation.from_columns.join(", ")
    };
    let to = if relation.to_columns.is_empty() {
        String::new()
    } else {
        relation.to_columns.join(", ")
    };
    if to.is_empty() {
        from
    } else {
        format!("{from} → {to}")
    }
}

fn hit_test_edge(
    schema: &DiagramSchema,
    positions: &HashMap<TableId, (f32, f32)>,
    expanded: &HashSet<TableId>,
    viewport: &Viewport,
    local_x: f32,
    local_y: f32,
) -> Option<usize> {
    let mut best: Option<(f32, usize)> = None;
    for (index, relation) in schema.relations.iter().enumerate() {
        let Some(route) = relation_route(schema, positions, expanded, relation) else {
            continue;
        };
        let screen_points: Vec<(f32, f32)> = route
            .iter()
            .map(|&(x, y)| viewport.to_screen(x, y))
            .collect();
        for segment in screen_points.windows(2) {
            let distance = distance_to_segment(
                local_x,
                local_y,
                segment[0].0,
                segment[0].1,
                segment[1].0,
                segment[1].1,
            );
            if distance <= EDGE_HIT_RADIUS
                && best.is_none_or(|(best_distance, _)| distance < best_distance)
            {
                best = Some((distance, index));
            }
        }
    }
    best.map(|(_, index)| index)
}

fn distance_to_segment(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let length_squared = dx * dx + dy * dy;
    if length_squared <= 0.0001 {
        return ((x - ax).powi(2) + (y - ay).powi(2)).sqrt();
    }
    let t = (((x - ax) * dx + (y - ay) * dy) / length_squared).clamp(0.0, 1.0);
    let px = ax + dx * t;
    let py = ay + dy * t;
    ((x - px).powi(2) + (y - py).powi(2)).sqrt()
}

fn content_bounds(
    schema: &DiagramSchema,
    positions: &HashMap<TableId, (f32, f32)>,
    expanded: &HashSet<TableId>,
) -> Option<(f32, f32, f32, f32)> {
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;
    for table in &schema.tables {
        let Some(&(x, y)) = positions.get(&table.id) else {
            continue;
        };
        let height = card_height(table.columns.len(), expanded.contains(&table.id));
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + ER_CARD_W);
        max_y = max_y.max(y + height);
        any = true;
    }
    any.then_some((min_x, min_y, max_x, max_y))
}

fn world_to_screen(
    bounds: Bounds<Pixels>,
    viewport: &Viewport,
    world: (f32, f32),
) -> Point<Pixels> {
    let (screen_x, screen_y) = viewport.to_screen(world.0, world.1);
    point(
        bounds.origin.x + px(screen_x),
        bounds.origin.y + px(screen_y),
    )
}

fn column_badge(label: &'static str, color: Hsla, zoom: f32, theme: &Theme) -> AnyElement {
    div()
        .flex_shrink_0()
        .h(px((13.0 * zoom).max(3.0)))
        .px(px((2.5 * zoom).max(1.0)))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px((2.5 * zoom).max(1.0)))
        .bg(theme.background.opacity(0.55))
        .border_1()
        .border_color(color.opacity(0.45))
        .text_size(px((8.0 * zoom).max(1.0)))
        .font_semibold()
        .text_color(color)
        .child(label)
        .into_any_element()
}

fn zoom_control_button(
    id: &'static str,
    label: String,
    min_width: f32,
    theme: &Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let foreground = theme.muted_foreground;
    let hover_background = theme.secondary.opacity(0.45);
    let hover_foreground = theme.foreground;
    div()
        .id(id)
        .test_support()
        .debug_selector(move || id.to_string())
        .h(px(22.))
        .min_w(px(min_width))
        .px(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .text_xs()
        .font_medium()
        .text_color(foreground)
        .cursor_pointer()
        .hover(move |this| this.bg(hover_background).text_color(hover_foreground))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(label)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::Root;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Bounds, Entity, ScrollDelta, TestAppContext, VisualTestContext, point, px,
    };
    use kestrel_core::{
        AuthMethod, ColumnMeta, ConnectionColor, ConnectionProfile, ConnectionProvider, CoreResult,
        DiagramColumn, DiagramRelation, DiagramSchema, DiagramScope, DiagramTable, Environment,
        InMemoryProfileStore, InMemorySecretStore, ProfileService, ProviderFactory,
        ProviderRegistry, QueryRequest, SecretKey, SecretStore, ServiceKind, SqlProvider, TableId,
        TableRef, TabularResult,
    };
    use uuid::Uuid;

    use super::{DiagramLoadState, DiagramPanel};
    use crate::connections::ConnectionManager;
    use crate::graph::er_layout::{ER_CARD_W, ER_ROW_H, card_height};
    use crate::graph::viewport::Viewport;
    use crate::runtime::TokioRuntime;
    use crate::state::{AppServices, ProfilesModel};
    use crate::test_support::TestAiAssistant;

    fn col(name: &str, sql_type: &str, is_pk: bool, is_fk: bool) -> DiagramColumn {
        DiagramColumn {
            name: name.to_string(),
            sql_type: sql_type.to_string(),
            is_pk,
            is_fk,
            nullable: !is_pk,
        }
    }

    fn table(schema: &str, name: &str, columns: Vec<DiagramColumn>) -> DiagramTable {
        DiagramTable {
            id: TableId {
                schema: schema.to_string(),
                name: name.to_string(),
            },
            columns,
        }
    }

    fn relation(from: &str, from_col: &str, to: &str, to_col: &str) -> DiagramRelation {
        DiagramRelation {
            name: format!("fk_{from}_{to}"),
            from_table: TableId {
                schema: "public".to_string(),
                name: from.to_string(),
            },
            from_columns: vec![from_col.to_string()],
            to_table: TableId {
                schema: "public".to_string(),
                name: to.to_string(),
            },
            to_columns: vec![to_col.to_string()],
        }
    }

    fn sample_schema() -> DiagramSchema {
        DiagramSchema {
            tables: vec![
                table(
                    "public",
                    "users",
                    vec![
                        col("id", "bigint", true, false),
                        col("name", "text", false, false),
                        col("email", "text", false, false),
                    ],
                ),
                table(
                    "public",
                    "orders",
                    vec![
                        col("id", "bigint", true, false),
                        col("user_id", "bigint", false, true),
                        col("total", "numeric", false, false),
                    ],
                ),
                table(
                    "public",
                    "order_items",
                    vec![
                        col("id", "bigint", true, false),
                        col("order_id", "bigint", false, true),
                        col("product_id", "bigint", false, true),
                        col("quantity", "int", false, false),
                    ],
                ),
                table(
                    "public",
                    "products",
                    vec![
                        col("id", "bigint", true, false),
                        col("title", "text", false, false),
                    ],
                ),
                table(
                    "public",
                    "user_sessions",
                    vec![
                        col("id", "bigint", true, false),
                        col("user_id", "bigint", false, true),
                        col("token", "text", false, false),
                    ],
                ),
            ],
            relations: vec![
                relation("orders", "user_id", "users", "id"),
                relation("order_items", "order_id", "orders", "id"),
                relation("order_items", "product_id", "products", "id"),
                relation("user_sessions", "user_id", "users", "id"),
            ],
            truncated: false,
        }
    }

    fn wide_schema() -> DiagramSchema {
        let mut columns = vec![col("id", "bigint", true, false)];
        for index in 0..14 {
            columns.push(col(
                &format!("column_{index}"),
                if index % 2 == 0 { "text" } else { "integer" },
                false,
                index == 3,
            ));
        }
        DiagramSchema {
            tables: vec![table("public", "wide_table", columns)],
            relations: Vec::new(),
            truncated: false,
        }
    }

    fn three_wide_schema() -> DiagramSchema {
        let make = |name: &str| {
            let mut columns = vec![col("id", "bigint", true, false)];
            for index in 0..14 {
                columns.push(col(&format!("column_{index}"), "text", false, false));
            }
            table("public", name, columns)
        };
        DiagramSchema {
            tables: vec![make("wide_a"), make("wide_b"), make("wide_c")],
            relations: Vec::new(),
            truncated: false,
        }
    }

    fn test_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "local",
            ServiceKind::Postgres,
            Environment::Dev,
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

    struct FakeDiagramProvider {
        profile: ConnectionProfile,
        schema: DiagramSchema,
        load_count: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ConnectionProvider for FakeDiagramProvider {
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
    impl SqlProvider for FakeDiagramProvider {
        async fn list_databases(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["postgres".to_string(), "analytics".to_string()])
        }

        async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
            Ok(Vec::new())
        }

        async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
            Ok(Vec::new())
        }

        async fn load_diagram(&self, _scope: DiagramScope) -> CoreResult<DiagramSchema> {
            self.load_count.fetch_add(1, Ordering::SeqCst);
            Ok(self.schema.clone())
        }

        async fn execute(&self, _request: QueryRequest) -> CoreResult<TabularResult> {
            Ok(TabularResult::empty())
        }
    }

    struct FakeDiagramFactory {
        schema: DiagramSchema,
        load_count: Arc<AtomicUsize>,
        gated_database: Option<String>,
        gate: Option<Arc<tokio::sync::Semaphore>>,
    }

    #[async_trait]
    impl ProviderFactory for FakeDiagramFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Postgres
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            let gate = if self.gated_database.as_deref() == profile.database.as_deref() {
                self.gate.clone()
            } else {
                None
            };
            if let Some(gate) = &gate {
                gate.acquire().await.expect("gate open").forget();
            }
            Ok(Arc::new(FakeDiagramProvider {
                profile: profile.clone(),
                schema: self.schema.clone(),
                load_count: self.load_count.clone(),
            }))
        }
    }

    fn install_services(
        cx: &mut gpui_kit::App,
        schema: DiagramSchema,
        load_count: Arc<AtomicUsize>,
        gate: Option<(String, Arc<tokio::sync::Semaphore>)>,
    ) {
        let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
        let profiles = Arc::new(ProfileService::new(
            Arc::new(InMemoryProfileStore::new()),
            secrets.clone(),
        ));
        let providers = ProviderRegistry::new();
        providers.register(Arc::new(FakeDiagramFactory {
            schema,
            load_count,
            gated_database: gate.as_ref().map(|(database, _)| database.clone()),
            gate: gate.map(|(_, gate)| gate),
        }));
        cx.set_global(TokioRuntime::new().expect("test I/O runtime"));
        cx.set_global(AppServices {
            profiles,
            secrets,
            providers: Arc::new(providers),
            ai: Arc::new(TestAiAssistant::new()),
            startup_warning: None,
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
        assert!(ready(cx), "timed out waiting for the diagram panel");
    }

    fn build_panel_with(
        cx: &mut TestAppContext,
        schema: DiagramSchema,
        database: Option<String>,
        scope: DiagramScope,
        gate: Option<(String, Arc<tokio::sync::Semaphore>)>,
    ) -> (
        Entity<DiagramPanel>,
        &mut VisualTestContext,
        Arc<AtomicUsize>,
        ConnectionProfile,
    ) {
        cx.executor().allow_parking();
        let profile = test_profile();
        let load_count = Arc::new(AtomicUsize::new(0));
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            install_services(cx, schema, load_count.clone(), gate);
        });
        let captured: std::rc::Rc<std::cell::RefCell<Option<Entity<DiagramPanel>>>> =
            std::rc::Rc::default();
        let capture = captured.clone();
        let window_profile = profile.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profiles = cx.new(|_| ProfilesModel::new(vec![window_profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                DiagramPanel::new(
                    window_profile.clone(),
                    connections,
                    database.clone(),
                    scope.clone(),
                    window,
                    cx,
                )
            });
            *capture.borrow_mut() = Some(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the diagram panel");
        (panel, vcx, load_count, profile)
    }

    fn build_panel(
        cx: &mut TestAppContext,
    ) -> (
        Entity<DiagramPanel>,
        &mut VisualTestContext,
        Arc<AtomicUsize>,
        ConnectionProfile,
    ) {
        build_panel_with(
            cx,
            sample_schema(),
            Some("postgres".to_string()),
            DiagramScope::Database,
            None,
        )
    }

    fn wait_ready(panel: &Entity<DiagramPanel>, vcx: &mut VisualTestContext) {
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.load_state(), DiagramLoadState::Ready(_))
            })
        });
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
    }

    fn sorted_table_index(
        panel: &Entity<DiagramPanel>,
        vcx: &VisualTestContext,
        name: &str,
    ) -> usize {
        panel.read_with(vcx, |panel, _| {
            let schema = panel.schema().expect("diagram ready");
            let mut ids: Vec<TableId> =
                schema.tables.iter().map(|table| table.id.clone()).collect();
            ids.sort();
            ids.iter()
                .position(|id| id.name == name)
                .expect("table exists")
        })
    }

    fn id(schema: &str, name: &str) -> TableId {
        TableId {
            schema: schema.to_string(),
            name: name.to_string(),
        }
    }

    #[gpui_kit::test]
    fn loads_from_fake_provider_and_renders_tables_and_relations(cx: &mut TestAppContext) {
        let (panel, vcx, load_count, _profile) = build_panel(cx);
        wait_ready(&panel, vcx);
        assert_eq!(load_count.load(Ordering::SeqCst), 1);

        panel.read_with(vcx, |panel, _| {
            let schema = panel.schema().expect("schema loaded");
            assert_eq!(schema.tables.len(), 5);
            assert_eq!(schema.relations.len(), 4);
            assert_eq!(panel.positions().len(), schema.tables.len());
            assert_eq!(panel.diagram_title(), "diagram [postgres]");
            assert_eq!(
                schema.relations[0].from_columns,
                vec!["user_id".to_string()]
            );
        });

        assert!(vcx.debug_bounds("diagram-panel").is_some());
        assert!(vcx.debug_bounds("diagram-toolbar").is_some());
        assert!(vcx.debug_bounds("diagram-canvas").is_some());
        assert!(vcx.debug_bounds("diagram-card-0").is_some());
        assert!(vcx.debug_bounds("diagram-counts").is_some());
        assert!(vcx.debug_bounds("diagram-scope").is_some());
    }

    #[gpui_kit::test]
    fn selecting_table_tracks_neighbors_and_dims_unrelated_cards(cx: &mut TestAppContext) {
        let (panel, vcx, _loads, _profile) = build_panel(cx);
        wait_ready(&panel, vcx);
        let users_index = sorted_table_index(&panel, vcx, "users");

        vcx.update(|window, cx| window.click(("diagram-card", users_index), cx));
        vcx.run_until_parked();

        panel.read_with(vcx, |panel, _| {
            assert_eq!(
                panel.selected_table().map(|table| table.name.as_str()),
                Some("users")
            );
            assert!(panel.drag_state.is_none(), "mouse up clears the card drag");
            let highlighted = panel.highlighted_tables().expect("table selected");
            let users = id("public", "users");
            let orders = id("public", "orders");
            let sessions = id("public", "user_sessions");
            let products = id("public", "products");
            let items = id("public", "order_items");
            assert!(highlighted.contains(&users));
            assert!(highlighted.contains(&orders));
            assert!(highlighted.contains(&sessions));
            assert!(!highlighted.contains(&products));
            assert!(!highlighted.contains(&items));
            assert_eq!(
                panel.related_tables(&users),
                vec![orders, sessions],
                "related tables are sorted one-hop FK neighbors"
            );
        });
    }

    #[gpui_kit::test]
    fn dragging_a_table_card_updates_its_world_position(cx: &mut TestAppContext) {
        let (panel, vcx, _loads, _profile) = build_panel(cx);
        wait_ready(&panel, vcx);
        let users_index = sorted_table_index(&panel, vcx, "users");
        let users = id("public", "users");
        let selector = match users_index {
            0 => "diagram-card-0",
            1 => "diagram-card-1",
            2 => "diagram-card-2",
            3 => "diagram-card-3",
            4 => "diagram-card-4",
            other => panic!("unexpected users card index {other}"),
        };
        let bounds = vcx.debug_bounds(selector).expect("users card is on screen");
        let from = bounds.center();
        let to = point(from.x + px(40.0), from.y + px(30.0));
        let (before, zoom) = panel.read_with(vcx, |panel, _| {
            (panel.positions()[&users], panel.viewport().zoom)
        });

        vcx.update(|window, cx| window.drag(from, to, cx));
        vcx.run_until_parked();

        panel.read_with(vcx, |panel, _| {
            let after = panel.positions()[&users];
            assert!(
                (after.0 - before.0 - 40.0 / zoom).abs() < 1.5,
                "card should move horizontally by screen dx / zoom: before={before:?}, after={after:?}, zoom={zoom}"
            );
            assert!(
                (after.1 - before.1 - 30.0 / zoom).abs() < 1.5,
                "card should move vertically by screen dy / zoom: before={before:?}, after={after:?}, zoom={zoom}"
            );
            assert!(panel.drag_state.is_none());
            assert_eq!(
                panel.selected_table().map(|table| table.name.as_str()),
                Some("users")
            );
        });
    }

    #[gpui_kit::test]
    fn search_enter_cycles_matches_and_centers_the_selected_table(cx: &mut TestAppContext) {
        let (panel, vcx, _loads, _profile) = build_panel(cx);
        wait_ready(&panel, vcx);
        let search = panel.read_with(vcx, |panel, _| panel.search_input().clone());
        vcx.update(|window, cx| {
            window.activate_window();
            search.update(cx, |input, cx| input.focus(window, cx));
            window.render_frame(cx);
        });
        vcx.run_until_parked();
        vcx.simulate_input("user");
        vcx.run_until_parked();

        let matches = panel.read_with(vcx, |panel, _| panel.search_matches().to_vec());
        assert_eq!(
            matches,
            vec![id("public", "user_sessions"), id("public", "users")],
            "search matches are filtered case-insensitively and sorted"
        );

        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.selected_table().cloned()),
            Some(matches[0].clone())
        );

        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.selected_table().cloned()),
            Some(matches[1].clone())
        );

        panel.read_with(vcx, |panel, _| {
            let selected = panel.selected_table().expect("table selected");
            let (x, y) = panel.positions()[selected];
            let height = crate::graph::er_layout::card_height(3, false);
            let bounds = panel.canvas_bounds.get();
            let view_w = bounds.size.width.as_f32();
            let view_h = bounds.size.height.as_f32();
            let (screen_x, screen_y) = panel
                .viewport()
                .to_screen(x + ER_CARD_W * 0.5, y + height * 0.5);
            assert!((screen_x - view_w * 0.5).abs() < 1.0);
            assert!((screen_y - view_h * 0.5).abs() < 1.0);
        });

        // The third Enter wraps back to the first match.
        vcx.update(|window, cx| window.press("enter", cx));
        vcx.run_until_parked();
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.selected_table().cloned()),
            Some(matches[0].clone())
        );
    }

    #[gpui_kit::test]
    fn set_profile_updates_color_without_reloading(cx: &mut TestAppContext) {
        let (panel, vcx, loads, profile) = build_panel(cx);
        wait_ready(&panel, vcx);
        let loads_before = loads.load(Ordering::SeqCst);
        let mut colored = profile.clone();
        colored.color = Some(ConnectionColor::Rose);
        panel.update(vcx, |panel, cx| panel.set_profile(colored.clone(), cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));

        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.profile().color, Some(ConnectionColor::Rose));
            assert!(matches!(panel.load_state(), DiagramLoadState::Ready(_)));
            assert_eq!(panel.diagram_title(), "diagram [postgres]");
        });
        assert_eq!(
            loads.load(Ordering::SeqCst),
            loads_before,
            "a color edit must repaint without reloading the diagram"
        );
    }

    #[gpui_kit::test]
    fn clicking_more_footer_expands_and_collapses_wide_table(cx: &mut TestAppContext) {
        let (panel, vcx, _loads, _profile) = build_panel_with(
            cx,
            wide_schema(),
            Some("postgres".to_string()),
            DiagramScope::Database,
            None,
        );
        wait_ready(&panel, vcx);
        let wide = id("public", "wide_table");
        assert!(
            !panel.read_with(vcx, |panel, _| panel.expanded_tables().contains(&wide)),
            "wide tables start collapsed"
        );
        let collapsed_bounds = vcx
            .debug_bounds("diagram-card-0")
            .expect("wide table card is visible");

        vcx.update(|window, cx| window.click(("diagram-more", 0usize), cx));
        vcx.run_until_parked();
        assert!(
            panel.read_with(vcx, |panel, _| panel.expanded_tables().contains(&wide)),
            "clicking +N more expands the table"
        );
        vcx.update(|window, cx| window.render_frame(cx));
        let expanded_bounds = vcx
            .debug_bounds("diagram-card-0")
            .expect("expanded card is visible");
        let zoom = panel.read_with(vcx, |panel, _| panel.viewport().zoom);
        assert!(
            (expanded_bounds.size.height.as_f32()
                - collapsed_bounds.size.height.as_f32()
                - 2.0 * ER_ROW_H * zoom)
                .abs()
                < 1.0,
            "expanded card should grow by the two newly visible rows"
        );

        vcx.update(|window, cx| window.click(("diagram-more", 0usize), cx));
        vcx.run_until_parked();
        assert!(
            !panel.read_with(vcx, |panel, _| panel.expanded_tables().contains(&wide)),
            "clicking the footer again collapses the table"
        );
    }

    #[gpui_kit::test]
    fn scroll_wheel_pans_in_scroll_direction(cx: &mut TestAppContext) {
        let (panel, vcx, _loads, _profile) = build_panel(cx);
        wait_ready(&panel, vcx);
        let pan_before = panel.read_with(vcx, |panel, _| {
            let viewport = panel.viewport();
            (viewport.pan_x, viewport.pan_y)
        });
        vcx.update(|window, cx| {
            window.scroll(
                "diagram-canvas",
                ScrollDelta::Pixels(point(px(30.0), px(20.0))),
                cx,
            );
        });
        vcx.run_until_parked();
        let pan_after = panel.read_with(vcx, |panel, _| {
            let viewport = panel.viewport();
            (viewport.pan_x, viewport.pan_y)
        });
        assert!(
            (pan_after.0 - pan_before.0 - 30.0).abs() < 1e-3,
            "scroll dx should pan right: before={pan_before:?}, after={pan_after:?}"
        );
        assert!(
            (pan_after.1 - pan_before.1 - 20.0).abs() < 1e-3,
            "scroll dy should pan down: before={pan_before:?}, after={pan_after:?}"
        );
    }

    #[gpui_kit::test]
    fn first_auto_fit_and_bounds_change_schedule_a_repaint(cx: &mut TestAppContext) {
        let (panel, vcx, _loads, _profile) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.load_state(), DiagramLoadState::Ready(_))
            })
        });
        panel.update(vcx, |panel, cx| {
            panel.canvas_bounds.set(Bounds::default());
            panel.pending_fit = true;
            panel.viewport = Viewport::default();
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        let fit_callbacks = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert!(
            fit_callbacks >= 1,
            "auto-fit during prepaint must schedule a follow-up repaint"
        );
        assert!(!panel.read_with(vcx, |panel, _| panel.pending_fit));
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vcx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "the settled frame must not keep scheduling repaints"
        );

        panel.update(vcx, |panel, cx| {
            panel.canvas_bounds.set(Bounds::default());
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        let bounds_callbacks = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert!(
            bounds_callbacks >= 1,
            "a canvas bounds change must schedule a repaint"
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vcx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "unchanged bounds must not keep scheduling repaints"
        );
    }

    #[gpui_kit::test]
    fn expanding_a_card_shifts_cards_below_it_in_the_same_column(cx: &mut TestAppContext) {
        let (panel, vcx, _loads, _profile) = build_panel_with(
            cx,
            three_wide_schema(),
            Some("postgres".to_string()),
            DiagramScope::Database,
            None,
        );
        wait_ready(&panel, vcx);
        let wide_a = id("public", "wide_a");
        let wide_b = id("public", "wide_b");
        let wide_c = id("public", "wide_c");
        let (before_a, before_b, before_c) = panel.read_with(vcx, |panel, _| {
            let positions = panel.positions();
            (positions[&wide_a], positions[&wide_b], positions[&wide_c])
        });
        assert_eq!(before_b.1, before_a.1, "wide_b sits beside wide_a");
        assert!(before_c.1 > before_a.1, "wide_c sits below wide_a");
        assert!((before_c.0 - before_a.0).abs() < 1.0);

        let index_a = sorted_table_index(&panel, vcx, "wide_a");
        vcx.update(|window, cx| window.click(("diagram-more", index_a), cx));
        vcx.run_until_parked();
        let delta = card_height(15, true) - card_height(15, false);
        assert_eq!(delta, 2.0 * ER_ROW_H);
        panel.read_with(vcx, |panel, _| {
            let positions = panel.positions();
            assert!(panel.expanded_tables().contains(&wide_a));
            assert_eq!(positions[&wide_a], before_a);
            assert_eq!(positions[&wide_b], before_b);
            assert!(
                (positions[&wide_c].1 - (before_c.1 + delta)).abs() < 1e-4,
                "card below should move down by the height delta"
            );
        });

        vcx.update(|window, cx| window.click(("diagram-more", index_a), cx));
        vcx.run_until_parked();
        panel.read_with(vcx, |panel, _| {
            let positions = panel.positions();
            assert!(!panel.expanded_tables().contains(&wide_a));
            assert!((positions[&wide_c].1 - before_c.1).abs() < 1e-4);
        });
    }

    #[gpui_kit::test]
    fn waits_for_secondary_database_connection_before_loading(cx: &mut TestAppContext) {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let (panel, vcx, loads, _profile) = build_panel_with(
            cx,
            sample_schema(),
            Some("analytics".to_string()),
            DiagramScope::Database,
            Some(("analytics".to_string(), gate.clone())),
        );
        // The secondary database session is still connecting, so the panel stays in Loading.
        std::thread::sleep(Duration::from_millis(20));
        vcx.run_until_parked();
        panel.read_with(vcx, |panel, _| {
            assert!(matches!(panel.load_state(), DiagramLoadState::Loading));
            assert_eq!(panel.diagram_title(), "diagram [analytics]");
        });
        assert_eq!(loads.load(Ordering::SeqCst), 0);

        gate.add_permits(1);
        wait_ready(&panel, vcx);
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        panel.read_with(vcx, |panel, _| {
            assert_eq!(panel.database(), Some("analytics"));
            assert_eq!(panel.scope(), &DiagramScope::Database);
        });
    }
}
