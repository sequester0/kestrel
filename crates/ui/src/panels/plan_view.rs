//! Visual execution plan explorer.
//!
//! [`PlanView`] renders a parsed [`ExecutionPlan`] as a collapsible operator tree with a
//! node inspector, bottleneck shortcuts, missing-index suggestions and a raw server payload
//! viewer. It never executes SQL and never mutates the plan payload: copy actions return the
//! exact raw server text.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _, StyledExt as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    DetailKind, ExecutionPlan, ExplainMode, MissingIndex, NodeId, NodeKind, PlanDetail, PlanIo,
    PlanNode, PlanWarning, Severity, WarningKind, pretty_raw,
};

use crate::graph::paint::{paint_cubic_edge, paint_dot_grid};
use crate::graph::viewport::{MAX_ZOOM, MIN_ZOOM, Viewport};
use crate::icons::Lucide;
use crate::panels::plan_graph::{
    PLAN_CARD_H, PLAN_CARD_W, PlanGraphLayout, PositionedPlanNode, layout_plan_graph,
};
use crate::syntax::highlight_text;

/// Display mode for the execution plan view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanMode {
    /// SSMS-style right-to-left data-flow graph.
    Graph,
    /// Collapsible operator tree.
    Tree,
    /// Raw server plan payload.
    Raw,
}

/// Height of the compact summary bar.
const SUMMARY_HEIGHT: Pixels = px(32.);

/// Height of one virtualized operator tree row.
const ROW_HEIGHT: Pixels = px(26.);

/// Width of the heat bar track in operator rows.
const HEAT_BAR_WIDTH: f32 = 56.;

/// Default width of the right-hand node inspector.
const INSPECTOR_WIDTH: Pixels = px(320.);

/// Padding kept around fitted graph content.
const GRAPH_FIT_PADDING: f32 = 32.0;

/// Multiplicative zoom step for the floating zoom controls.
const GRAPH_ZOOM_STEP: f32 = 1.2;

/// Corner radius of operator cards at 100% zoom.
const GRAPH_CARD_RADIUS: f32 = 6.0;

/// Active left-button pan gesture on the graph canvas.
#[derive(Debug, Clone, Copy)]
struct PanDrag {
    last_position: Point<Pixels>,
}

/// Precomputed world-space edge input passed to the canvas prepaint closure.
#[derive(Debug, Clone, Copy)]
struct GraphEdgeInput {
    from_world: (f32, f32),
    to_world: (f32, f32),
    thickness: f32,
    color: Hsla,
}

/// Screen-space edge computed by prepaint and handed to the paint closure.
#[derive(Debug, Clone, Copy)]
struct GraphEdgePaint {
    from: Point<Pixels>,
    to: Point<Pixels>,
    thickness: f32,
    color: Hsla,
}

/// Owned state passed from the canvas prepaint closure into its paint closure.
struct GraphPrepaint {
    bounds: Bounds<Pixels>,
    viewport: Viewport,
    edges: Vec<GraphEdgePaint>,
}

/// Visual plan explorer state for one connection's last execution plan.
pub struct PlanView {
    plan: Arc<ExecutionPlan>,
    collapsed: HashSet<NodeId>,
    visible: Vec<NodeId>,
    selected: Option<NodeId>,
    mode: PlanMode,
    last_visual_mode: PlanMode,
    viewport: Viewport,
    graph_layout: PlanGraphLayout,
    graph_bounds: Rc<Cell<Bounds<Pixels>>>,
    pending_fit: bool,
    pan_drag: Option<PanDrag>,
    raw_editor: Option<Entity<EditorState>>,
    missing_open: bool,
    scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
}

impl PlanView {
    /// Creates a plan view for `plan`, defaulting to Graph (or Raw for parse failures/empty plans).
    pub fn new(plan: Arc<ExecutionPlan>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let selected = initial_selection(&plan);
        let mode = default_mode(&plan);
        let graph_layout = layout_plan_graph(&plan);
        let mut this = Self {
            plan,
            collapsed: HashSet::new(),
            visible: Vec::new(),
            selected,
            mode,
            last_visual_mode: PlanMode::Graph,
            viewport: Viewport::default(),
            graph_layout,
            graph_bounds: Rc::new(Cell::new(Bounds::default())),
            pending_fit: true,
            pan_drag: None,
            raw_editor: None,
            missing_open: false,
            scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
        };
        this.rebuild_visible();
        this
    }

    /// Replaces the displayed plan, resetting collapse, selection, viewport, raw editor and banners.
    pub fn set_plan(
        &mut self,
        plan: Arc<ExecutionPlan>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected = initial_selection(&plan);
        self.mode = default_mode(&plan);
        self.last_visual_mode = PlanMode::Graph;
        self.viewport = Viewport::default();
        self.graph_layout = layout_plan_graph(&plan);
        self.pending_fit = true;
        self.pan_drag = None;
        self.plan = plan;
        self.collapsed.clear();
        self.missing_open = false;
        self.raw_editor = None;
        self.rebuild_visible();
        cx.notify();
    }

    /// Reveals `id` in the current visual mode.
    ///
    /// In Tree mode its collapsed ancestors are expanded and the row is scrolled into view.
    /// In Graph mode the node is selected and its card is centered. From Raw mode the last
    /// visual mode is restored first.
    pub fn reveal(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if self.mode == PlanMode::Raw {
            self.mode = match self.last_visual_mode {
                PlanMode::Tree => PlanMode::Tree,
                PlanMode::Graph | PlanMode::Raw => PlanMode::Graph,
            };
            self.last_visual_mode = self.mode;
        }
        match self.mode {
            PlanMode::Tree => {
                self.expand_ancestors(id);
                self.rebuild_visible();
                self.selected = Some(id);
                if let Some(index) = self.visible.iter().position(|visible| *visible == id) {
                    self.scroll.scroll_to_item(index, ScrollStrategy::Center);
                }
            }
            PlanMode::Graph => {
                self.selected = Some(id);
                self.center_graph_on(id);
            }
            PlanMode::Raw => {}
        }
        cx.notify();
    }

    /// Focuses the plan view so keyboard navigation works immediately.
    pub fn focus_view(&self, window: &mut Window, cx: &mut App) {
        self.focus_handle.focus(window, cx);
    }

    /// Whether the plan view or one of its descendants (such as the raw editor) has focus.
    pub fn has_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
    }

    /// Copies the exact raw server plan payload to the clipboard.
    pub fn copy_raw(&self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.plan.raw_plan.clone()));
    }

    /// Currently selected node, when one exists.
    pub fn selected(&self) -> Option<NodeId> {
        self.selected
    }

    /// Node ids currently visible in the tree, in display order.
    pub fn visible_nodes(&self) -> &[NodeId] {
        &self.visible
    }

    /// Whether the raw server payload is currently displayed.
    pub fn show_raw(&self) -> bool {
        self.mode == PlanMode::Raw
    }

    /// Current display mode.
    pub fn mode(&self) -> PlanMode {
        self.mode
    }

    fn root_nodes(&self) -> Vec<NodeId> {
        if !self.plan.roots.is_empty() {
            self.plan.roots.clone()
        } else {
            self.plan
                .nodes
                .iter()
                .filter(|node| node.parent.is_none())
                .map(|node| node.id)
                .collect()
        }
    }

    fn expand_ancestors(&mut self, id: NodeId) {
        let mut parent = self.plan.node(id).and_then(|node| node.parent);
        while let Some(parent_id) = parent {
            self.collapsed.remove(&parent_id);
            parent = self.plan.node(parent_id).and_then(|node| node.parent);
        }
    }

    /// Rebuilds the flattened pre-order list of visible nodes from the current collapse state.
    fn rebuild_visible(&mut self) {
        self.visible.clear();
        let mut roots = self.root_nodes();
        roots.reverse();

        let mut visited = HashSet::new();
        let mut stack = roots;
        while let Some(id) = stack.pop() {
            if !visited.insert(id) {
                continue;
            }
            let Some(node) = self.plan.node(id) else {
                continue;
            };
            self.visible.push(id);
            if self.collapsed.contains(&id) {
                continue;
            }
            for child in node.children.iter().rev() {
                stack.push(*child);
            }
        }
    }

    fn apply_fit(&mut self, bounds: Bounds<Pixels>) {
        let view_w = bounds.size.width.as_f32();
        let view_h = bounds.size.height.as_f32();
        let (min_x, min_y, max_x, max_y) = self.graph_layout.bounds;
        if view_w > 0.0 && view_h > 0.0 {
            self.viewport.fit(
                min_x,
                min_y,
                max_x,
                max_y,
                view_w,
                view_h,
                GRAPH_FIT_PADDING,
            );
        }
        self.pending_fit = false;
    }

    fn fit_graph_to_canvas(&mut self) {
        let bounds = self.graph_bounds.get();
        self.apply_fit(bounds);
    }

    fn center_graph_on(&mut self, id: NodeId) {
        let Some(position) = self.graph_layout.node(id).copied() else {
            return;
        };
        let (world_x, world_y) = position.center();
        let bounds = self.graph_bounds.get();
        let view_w = bounds.size.width.as_f32();
        let view_h = bounds.size.height.as_f32();
        self.viewport.center_on(world_x, world_y, view_w, view_h);
        if view_w > 0.0 && view_h > 0.0 {
            self.pending_fit = false;
        }
    }

    fn zoom_graph_at_center(&mut self, factor: f32) {
        let bounds = self.graph_bounds.get();
        let center_x = bounds.size.width.as_f32() * 0.5;
        let center_y = bounds.size.height.as_f32() * 0.5;
        self.viewport.zoom_at(center_x, center_y, factor);
        self.pending_fit = false;
    }

    fn reset_graph_zoom(&mut self) {
        let zoom = if self.viewport.zoom.is_finite() && self.viewport.zoom > 0.0 {
            self.viewport.zoom
        } else {
            1.0
        };
        self.zoom_graph_at_center(1.0 / zoom);
    }

    fn select_node(&mut self, id: NodeId, cx: &mut Context<Self>) {
        self.selected = Some(id);
        cx.notify();
    }

    fn toggle_node(&mut self, id: NodeId, cx: &mut Context<Self>) {
        let Some(node) = self.plan.node(id) else {
            return;
        };
        if node.children.is_empty() {
            return;
        }
        let was_collapsed = self.collapsed.remove(&id);
        if !was_collapsed {
            self.collapsed.insert(id);
        }
        self.rebuild_visible();
        if !was_collapsed
            && self
                .selected
                .is_some_and(|selected| !self.visible.contains(&selected))
        {
            self.selected = Some(id);
        }
        cx.notify();
    }

    fn select_relative(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.visible.is_empty() {
            return;
        }
        let current = self
            .selected
            .and_then(|selected| self.visible.iter().position(|id| *id == selected));
        let next = match (current, delta) {
            (Some(index), -1) => index.saturating_sub(1),
            (Some(index), 1) => (index + 1).min(self.visible.len() - 1),
            (None, -1) => self.visible.len() - 1,
            (None, _) => 0,
            (Some(index), _) => index,
        };
        let id = self.visible[next];
        self.selected = Some(id);
        self.scroll.scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn navigate_left(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.selected else {
            return;
        };
        let Some(node) = self.plan.node(selected) else {
            return;
        };
        if !node.children.is_empty() && !self.collapsed.contains(&selected) {
            self.collapsed.insert(selected);
            self.rebuild_visible();
            cx.notify();
            return;
        }
        if let Some(parent) = node.parent {
            self.selected = Some(parent);
            if let Some(index) = self.visible.iter().position(|id| *id == parent) {
                self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
            }
            cx.notify();
        }
    }

    fn navigate_right(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.selected else {
            return;
        };
        let Some(node) = self.plan.node(selected) else {
            return;
        };
        let Some(first_child) = node.children.first().copied() else {
            return;
        };
        if self.collapsed.remove(&selected) {
            self.rebuild_visible();
            cx.notify();
            return;
        }
        self.selected = Some(first_child);
        if let Some(index) = self.visible.iter().position(|id| *id == first_child) {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn select_graph_node(&mut self, id: NodeId, center: bool, cx: &mut Context<Self>) {
        if self.plan.node(id).is_none() {
            return;
        }
        self.selected = Some(id);
        if center {
            self.center_graph_on(id);
        }
        cx.notify();
    }

    fn navigate_graph_left(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.selected else {
            return;
        };
        if let Some(parent) = self.plan.node(selected).and_then(|node| node.parent) {
            self.select_graph_node(parent, true, cx);
        }
    }

    fn navigate_graph_right(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.selected else {
            return;
        };
        if let Some(child) = self
            .plan
            .node(selected)
            .and_then(|node| node.children.first().copied())
        {
            self.select_graph_node(child, true, cx);
        }
    }

    fn navigate_graph_vertical(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(selected) = self.selected else {
            if let Some(first) = self.root_nodes().first().copied() {
                self.select_graph_node(first, true, cx);
            }
            return;
        };
        let parent = self.plan.node(selected).and_then(|node| node.parent);
        let siblings = match parent {
            Some(parent_id) => self
                .plan
                .node(parent_id)
                .map(|node| node.children.clone())
                .unwrap_or_default(),
            None => self.root_nodes(),
        };
        if let Some(index) = siblings.iter().position(|id| *id == selected) {
            let next_index = if delta < 0 {
                index.checked_sub(1)
            } else {
                index.checked_add(1).filter(|next| *next < siblings.len())
            };
            if let Some(next_index) = next_index {
                let next = siblings[next_index];
                self.select_graph_node(next, true, cx);
                return;
            }
        }

        let Some(current) = self.graph_layout.node(selected).copied() else {
            return;
        };
        let mut best: Option<(f32, f32, NodeId)> = None;
        for candidate in &self.graph_layout.nodes {
            if candidate.id == selected {
                continue;
            }
            let dy = candidate.y - current.y;
            let vertical_gap = if delta < 0 { -dy } else { dy };
            if vertical_gap <= 0.5 {
                continue;
            }
            let horizontal_distance = (candidate.x - current.x).abs();
            let is_better = match best {
                None => true,
                Some((best_gap, best_distance, _)) => {
                    vertical_gap < best_gap
                        || (vertical_gap == best_gap && horizontal_distance < best_distance)
                }
            };
            if is_better {
                best = Some((vertical_gap, horizontal_distance, candidate.id));
            }
        }
        if let Some((_, _, id)) = best {
            self.select_graph_node(id, true, cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
        let handled = match self.mode {
            PlanMode::Raw => false,
            PlanMode::Tree => match event.keystroke.key.as_str() {
                "up" => {
                    self.select_relative(-1, cx);
                    true
                }
                "down" => {
                    self.select_relative(1, cx);
                    true
                }
                "left" => {
                    self.navigate_left(cx);
                    true
                }
                "right" => {
                    self.navigate_right(cx);
                    true
                }
                _ => false,
            },
            PlanMode::Graph => match event.keystroke.key.as_str() {
                "up" => {
                    self.navigate_graph_vertical(-1, cx);
                    true
                }
                "down" => {
                    self.navigate_graph_vertical(1, cx);
                    true
                }
                "left" => {
                    self.navigate_graph_left(cx);
                    true
                }
                "right" => {
                    self.navigate_graph_right(cx);
                    true
                }
                _ => false,
            },
        };
        if handled {
            cx.stop_propagation();
        }
    }

    fn set_mode(&mut self, mode: PlanMode, window: &mut Window, cx: &mut Context<Self>) {
        if mode == PlanMode::Raw {
            self.ensure_raw_editor(window, cx);
        } else {
            self.last_visual_mode = mode;
        }
        self.mode = mode;
        if mode != PlanMode::Graph {
            self.pan_drag = None;
        }
        cx.notify();
    }

    fn ensure_raw_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.raw_editor.is_some() {
            return;
        }
        let text = pretty_raw(&self.plan);
        let language = match self.plan.raw_format {
            kestrel_core::PlanFormat::Json => "json",
            kestrel_core::PlanFormat::Xml => "html",
        };
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language(language)
                .line_number(true)
                .soft_wrap(false);
            editor.set_readonly(true, cx);
            editor.set_value(text, window, cx);
            editor
        });
        self.raw_editor = Some(editor);
    }

    fn render_summary(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let mode_label = match self.plan.mode {
            ExplainMode::Estimated => "Estimated",
            ExplainMode::Actual => "Actual",
        };
        let (mode_fg, mode_bg, mode_border) = match self.plan.mode {
            ExplainMode::Estimated => (
                theme.muted_foreground,
                theme.secondary.opacity(0.6),
                theme.border,
            ),
            ExplainMode::Actual => (
                theme.success,
                theme.success.opacity(0.14),
                theme.success.opacity(0.35),
            ),
        };

        let mut left = h_flex().min_w_0().flex_1().items_center().gap_2().child(
            h_flex()
                .flex_shrink_0()
                .h(px(18.))
                .px(px(6.))
                .items_center()
                .rounded_full()
                .bg(mode_bg)
                .border_1()
                .border_color(mode_border)
                .text_xs()
                .font_medium()
                .text_color(mode_fg)
                .child(mode_label),
        );

        let mut metric_parts: Vec<String> = Vec::new();
        if let Some(execution_ms) = self.plan.execution_ms {
            metric_parts.push(format_ms(execution_ms));
            if let Some(planning_ms) = self.plan.planning_ms {
                metric_parts.push(format!("plan {}", format_ms(planning_ms)));
            }
        } else if let Some(cost) = self.plan.total_cost {
            metric_parts.push(format!("cost {}", format_cost(cost)));
        } else if let Some(planning_ms) = self.plan.planning_ms {
            metric_parts.push(format!("plan {}", format_ms(planning_ms)));
        }
        if !metric_parts.is_empty() {
            left = left.child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(metric_parts.join(" · ")),
            );
        }

        let ops = self
            .plan
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Operator)
            .count();
        let ops_label = if ops == 1 {
            "1 op".to_string()
        } else {
            format!("{ops} ops")
        };
        left = left.child(
            div()
                .flex_shrink_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(ops_label),
        );

        let shown_pills = self.plan.bottlenecks.len().min(3);
        for (index, bottleneck) in self.plan.bottlenecks.iter().take(shown_pills).enumerate() {
            let color = severity_color(bottleneck.severity, theme);
            let hover_bg = color.opacity(0.20);
            let pill_name = self
                .plan
                .node(bottleneck.node_id)
                .map(|node| node.operator.clone())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| bottleneck.title.clone());
            let label = format!("{pill_name} · {}", format_pct(bottleneck.pct));
            let entity = cx.entity().downgrade();
            let node_id = bottleneck.node_id;
            left = left.child(
                h_flex()
                    .id(("plan-bottleneck", index))
                    .test_support()
                    .debug_selector(move || format!("plan-bottleneck-{index}"))
                    .h(px(20.))
                    .max_w(px(180.))
                    .min_w_0()
                    .flex_shrink(0.0)
                    .px(px(7.))
                    .items_center()
                    .rounded_full()
                    .cursor_pointer()
                    .text_xs()
                    .bg(color.opacity(0.12))
                    .text_color(color)
                    .border_1()
                    .border_color(color.opacity(0.30))
                    .hover(move |this| this.bg(hover_bg))
                    .on_click(move |_, _, cx| {
                        let _ = entity.update(cx, |this, cx| this.reveal(node_id, cx));
                    })
                    .child(div().min_w_0().truncate().whitespace_nowrap().child(label)),
            );
        }
        if let Some(extra) = self.plan.bottlenecks.len().checked_sub(3)
            && extra > 0
        {
            left = left.child(
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("+{extra}")),
            );
        }

        let graph_active = self.mode == PlanMode::Graph;
        let tree_active = self.mode == PlanMode::Tree;
        let raw_active = self.mode == PlanMode::Raw;
        let graph_toggle = h_flex()
            .id("plan-toggle-graph")
            .test_support()
            .debug_selector(|| "plan-toggle-graph".to_string())
            .h(px(20.))
            .px(px(6.))
            .items_center()
            .gap_1()
            .rounded(theme.radius)
            .cursor_pointer()
            .text_xs()
            .when(graph_active, |this| {
                this.bg(theme.popover)
                    .text_color(theme.foreground)
                    .font_medium()
            })
            .when(!graph_active, |this| {
                this.text_color(theme.muted_foreground)
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mode(PlanMode::Graph, window, cx);
            }))
            .child(Icon::from(Lucide::Network).xsmall())
            .child("Graph");
        let tree_toggle = h_flex()
            .id("plan-toggle-tree")
            .test_support()
            .debug_selector(|| "plan-toggle-tree".to_string())
            .h(px(20.))
            .px(px(6.))
            .items_center()
            .gap_1()
            .rounded(theme.radius)
            .cursor_pointer()
            .text_xs()
            .when(tree_active, |this| {
                this.bg(theme.popover)
                    .text_color(theme.foreground)
                    .font_medium()
            })
            .when(!tree_active, |this| this.text_color(theme.muted_foreground))
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mode(PlanMode::Tree, window, cx);
            }))
            .child(Icon::from(Lucide::Layers).xsmall())
            .child("Tree");
        let raw_toggle = h_flex()
            .id("plan-toggle-raw")
            .test_support()
            .debug_selector(|| "plan-toggle-raw".to_string())
            .h(px(20.))
            .px(px(6.))
            .items_center()
            .gap_1()
            .rounded(theme.radius)
            .cursor_pointer()
            .text_xs()
            .when(raw_active, |this| {
                this.bg(theme.popover)
                    .text_color(theme.foreground)
                    .font_medium()
            })
            .when(!raw_active, |this| this.text_color(theme.muted_foreground))
            .on_click(cx.listener(|this, _, window, cx| {
                this.set_mode(PlanMode::Raw, window, cx);
            }))
            .child(Icon::from(Lucide::FileCode).xsmall())
            .child("Raw");
        let toggle = h_flex()
            .flex_shrink_0()
            .h(px(22.))
            .p(px(1.))
            .items_center()
            .gap(px(1.))
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.6))
            .border_1()
            .border_color(theme.border)
            .child(graph_toggle)
            .child(tree_toggle)
            .child(raw_toggle);

        let copy_button = Button::new("plan-copy-raw")
            .ghost()
            .xsmall()
            .compact()
            .debug_selector(|| "plan-copy-raw".to_string())
            .icon(
                Icon::from(Lucide::Copy)
                    .xsmall()
                    .text_color(theme.muted_foreground),
            )
            .label("Copy")
            .tooltip("Copy raw plan payload")
            .accessibility_label("Copy raw plan payload")
            .on_click(cx.listener(|this, _, _, cx| this.copy_raw(cx)));

        h_flex()
            .id("plan-summary")
            .debug_selector(|| "plan-summary".to_string())
            .h(SUMMARY_HEIGHT)
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2()
            .bg(theme.secondary.opacity(0.25))
            .border_b_1()
            .border_color(theme.border)
            .child(left)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(toggle)
                    .child(copy_button),
            )
            .into_any_element()
    }

    fn render_parse_error(&self, theme: &Theme) -> AnyElement {
        let message = self.plan.parse_error.clone().unwrap_or_default();
        h_flex()
            .id("plan-parse-error")
            .debug_selector(|| "plan-parse-error".to_string())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .bg(theme.warning.opacity(0.08))
            .border_b_1()
            .border_color(theme.warning.opacity(0.35))
            .text_xs()
            .text_color(theme.warning)
            .child(Icon::from(Lucide::TriangleAlert).xsmall().flex_shrink_0())
            .child(div().min_w_0().child(format!(
                "Could not parse this plan — showing raw output instead. {message}"
            )))
            .into_any_element()
    }

    fn render_missing_indexes(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let count = self.plan.missing_indexes.len();
        let max_impact = self
            .plan
            .missing_indexes
            .iter()
            .map(|index| index.impact_pct)
            .fold(0.0_f64, f64::max);
        let summary = if count == 1 {
            format!(
                "1 missing index · up to {} impact",
                format_impact_pct(max_impact)
            )
        } else {
            format!(
                "{count} missing indexes · up to {} impact",
                format_impact_pct(max_impact)
            )
        };
        let chevron = if self.missing_open {
            Lucide::ChevronDown
        } else {
            Lucide::ChevronRight
        };
        let hover_bg = theme.secondary.opacity(0.45);
        let header = h_flex()
            .id("plan-missing-index-toggle")
            .test_support()
            .debug_selector(|| "plan-missing-index-toggle".to_string())
            .h(px(26.))
            .w_full()
            .min_w_0()
            .items_center()
            .gap_1p5()
            .px_2()
            .cursor_pointer()
            .text_xs()
            .hover(move |this| this.bg(hover_bg))
            .on_click(cx.listener(|this, _, _, cx| {
                this.missing_open = !this.missing_open;
                cx.notify();
            }))
            .child(
                Icon::from(chevron)
                    .xsmall()
                    .text_color(theme.muted_foreground),
            )
            .child(Icon::from(Lucide::Info).xsmall().text_color(theme.warning))
            .child(
                div()
                    .font_medium()
                    .text_color(theme.foreground)
                    .child(summary),
            );

        let mut banner = v_flex()
            .id("plan-missing-index-banner")
            .debug_selector(|| "plan-missing-index-banner".to_string())
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .bg(theme.warning.opacity(0.05))
            .border_b_1()
            .border_color(theme.border)
            .child(header);

        if self.missing_open {
            let mut list = v_flex().w_full().min_w_0().gap_2().px_3().pb_2();
            for (index, suggestion) in self.plan.missing_indexes.iter().enumerate() {
                let sql = suggestion.create_sql.clone();
                let highlighted = highlight_text(&suggestion.create_sql, "tsql", theme);
                let table = missing_index_table(suggestion);
                let copy_button = Button::new(("plan-missing-index-copy", index))
                    .outline()
                    .xsmall()
                    .compact()
                    .debug_selector(move || format!("plan-missing-index-copy-{index}"))
                    .icon(Icon::from(Lucide::Copy).xsmall())
                    .label("Copy SQL")
                    .tooltip("Copy CREATE INDEX statement")
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(sql.clone()));
                    });
                list = list.child(
                    v_flex()
                        .id(("plan-missing-index-item", index))
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .p_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.3))
                        .border_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .font_medium()
                                                .text_color(theme.foreground)
                                                .child(format!(
                                                    "{} impact",
                                                    format_impact_pct(suggestion.impact_pct)
                                                )),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(theme.muted_foreground)
                                                .child(table),
                                        ),
                                )
                                .child(copy_button),
                        )
                        .child(
                            div()
                                .id(("plan-missing-index-sql", index))
                                .w_full()
                                .min_w_0()
                                .font_family(theme.mono_font_family.clone())
                                .text_xs()
                                .overflow_x_scroll()
                                .child(highlighted),
                        ),
                );
            }
            banner = banner.child(list);
        }

        banner.into_any_element()
    }

    fn render_visual_mode(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let (main, container_id, debug_name): (AnyElement, &'static str, &'static str) =
            match self.mode {
                PlanMode::Graph => (self.render_graph(theme, cx), "plan-graph", "plan-graph"),
                _ => (self.render_tree(theme, cx), "plan-tree", "plan-tree"),
            };
        let inspector = self.render_inspector(theme);
        h_resizable("plan-view-split")
            .child(
                resizable_panel().size_range(px(60.)..Pixels::MAX).child(
                    div()
                        .id(container_id)
                        .debug_selector(move || debug_name.to_string())
                        .size_full()
                        .min_h_0()
                        .min_w_0()
                        .child(main),
                ),
            )
            .child(
                resizable_panel()
                    .size(INSPECTOR_WIDTH)
                    .size_range(px(60.)..px(480.))
                    .child(inspector),
            )
            .into_any_element()
    }

    fn render_graph(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if self.graph_layout.nodes.is_empty() {
            return v_flex()
                .id("plan-graph-empty")
                .debug_selector(|| "plan-graph-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(div().text_sm().text_color(theme.muted_foreground).child(
                    "No operator graph available. Switch to Raw to inspect the plan output.",
                ))
                .into_any_element();
        }

        let cached_bounds = self.graph_bounds.get();
        if self.pending_fit
            && cached_bounds.size.width > px(0.0)
            && cached_bounds.size.height > px(0.0)
        {
            self.apply_fit(cached_bounds);
        }

        let viewport = self.viewport;
        let zoom = if viewport.zoom.is_finite() && viewport.zoom > 0.0 {
            viewport.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
        let canvas_bounds = self.graph_bounds.get();
        let have_canvas_size =
            canvas_bounds.size.width > px(0.0) && canvas_bounds.size.height > px(0.0);
        let view_w = canvas_bounds.size.width.as_f32();
        let view_h = canvas_bounds.size.height.as_f32();

        let entity = cx.entity().downgrade();
        let focus_handle = self.focus_handle.clone();

        let positions: HashMap<NodeId, PositionedPlanNode> = self
            .graph_layout
            .nodes
            .iter()
            .map(|position| (position.id, *position))
            .collect();
        let edge_inputs: Vec<GraphEdgeInput> = self
            .graph_layout
            .edges
            .iter()
            .filter_map(|edge| {
                let from = positions.get(&edge.from)?;
                let to = positions.get(&edge.to)?;
                let color = match edge.severity {
                    Some(severity) => severity_color(severity, theme).opacity(0.85),
                    None => theme.muted_foreground.opacity(0.45),
                };
                Some(GraphEdgeInput {
                    from_world: (from.x, from.y + PLAN_CARD_H * 0.5),
                    to_world: (to.x + PLAN_CARD_W, to.y + PLAN_CARD_H * 0.5),
                    thickness: edge.thickness,
                    color,
                })
            })
            .collect();

        let mut cards: Vec<AnyElement> = Vec::new();
        for positioned in &self.graph_layout.nodes {
            let Some(node) = self.plan.node(positioned.id) else {
                continue;
            };
            let (screen_x, screen_y) = viewport.to_screen(positioned.x, positioned.y);
            let card_w = PLAN_CARD_W * zoom;
            let card_h = PLAN_CARD_H * zoom;
            if have_canvas_size
                && (screen_x + card_w < 0.0
                    || screen_x > view_w
                    || screen_y + card_h < 0.0
                    || screen_y > view_h)
            {
                continue;
            }
            cards.push(self.render_graph_card(
                node,
                screen_x,
                screen_y,
                entity.clone(),
                focus_handle.clone(),
                theme,
            ));
        }

        let zoom_controls = render_graph_zoom_controls(viewport.zoom, entity.clone(), theme);
        let dot_color = theme.muted_foreground.opacity(0.20);
        let bounds_cell = self.graph_bounds.clone();
        let pending_fit = self.pending_fit;
        let panning = self.pan_drag.is_some();
        let fallback_viewport = self.viewport;
        let prepaint_entity = entity.clone();
        let paint_entity = entity;
        let canvas = canvas(
            move |bounds, window, cx| {
                let previous_bounds = bounds_cell.get();
                let bounds_changed =
                    previous_bounds.origin != bounds.origin || previous_bounds.size != bounds.size;
                bounds_cell.set(bounds);
                let mut fit_applied = false;
                if pending_fit {
                    let _ = prepaint_entity.update(cx, |this, _| {
                        if this.pending_fit {
                            this.apply_fit(bounds);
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
                let edges = edge_inputs
                    .into_iter()
                    .map(|edge| {
                        let from = world_to_screen(bounds, &viewport, edge.from_world);
                        let to = world_to_screen(bounds, &viewport, edge.to_world);
                        GraphEdgePaint {
                            from,
                            to,
                            thickness: (edge.thickness * viewport.zoom).clamp(0.8, 8.0),
                            color: edge.color,
                        }
                    })
                    .collect();
                GraphPrepaint {
                    bounds,
                    viewport,
                    edges,
                }
            },
            move |_bounds, prepaint, window, _cx| {
                paint_dot_grid(prepaint.bounds, &prepaint.viewport, dot_color, window);
                for edge in &prepaint.edges {
                    paint_cubic_edge(edge.from, edge.to, edge.thickness, edge.color, true, window);
                }
                if panning {
                    let move_entity = paint_entity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                        if !phase.capture() {
                            return;
                        }
                        let mut consumed = false;
                        let pressed = event.pressed_button == Some(MouseButton::Left);
                        let _ = move_entity.update(cx, |this, cx| {
                            let Some(drag) = this.pan_drag.as_mut() else {
                                return;
                            };
                            consumed = true;
                            if !pressed {
                                this.pan_drag = None;
                                cx.notify();
                                return;
                            }
                            let dx = (event.position.x - drag.last_position.x).as_f32();
                            let dy = (event.position.y - drag.last_position.y).as_f32();
                            drag.last_position = event.position;
                            this.viewport.pan_x += dx;
                            this.viewport.pan_y += dy;
                            this.pending_fit = false;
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
                            if this.pan_drag.take().is_some() {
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

        let mut container = div()
            .id("plan-graph-canvas")
            .test_support()
            .debug_selector(|| "plan-graph-canvas".to_string())
            .relative()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(theme.background)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.pan_drag = Some(PanDrag {
                        last_position: event.position,
                    });
                    this.pending_fit = false;
                    cx.notify();
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                let bounds = this.graph_bounds.get();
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
            .child(canvas.size_full());
        for card in cards {
            container = container.child(card);
        }
        container = container.child(zoom_controls);
        container.into_any_element()
    }

    fn render_graph_card(
        &self,
        node: &PlanNode,
        screen_x: f32,
        screen_y: f32,
        entity: WeakEntity<PlanView>,
        focus_handle: FocusHandle,
        theme: &Theme,
    ) -> AnyElement {
        let node_id = node.id;
        let zoom = if self.viewport.zoom.is_finite() && self.viewport.zoom > 0.0 {
            self.viewport.zoom.clamp(MIN_ZOOM, MAX_ZOOM)
        } else {
            1.0
        };
        let is_selected = self.selected == Some(node_id);
        let is_statement = node.kind == NodeKind::Statement;
        let never_executed = node.rows.loops == Some(0.0);
        let has_time = plan_uses_time(&self.plan);
        let pct = node.cost.pct;
        let heat = heat_color(pct, theme);
        let heat_label = if has_time {
            format!("Time: {}", format_pct(pct))
        } else {
            format!("Cost: {}", format_pct(pct))
        };
        let card_bg = if is_selected {
            theme.list_active
        } else if is_statement {
            theme.secondary.opacity(0.35)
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
        let hover_border = theme.primary.opacity(0.6);
        let name_color = if never_executed {
            theme.foreground.opacity(0.55)
        } else {
            theme.foreground
        };
        let operator_size = px(12.0 * zoom);
        let target_size = px(10.0 * zoom);
        let pill_size = px(10.0 * zoom);
        let warning_icon_size = px(12.0 * zoom);

        let mut top_row = h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(px(4.0 * zoom))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_size(operator_size)
                    .font_semibold()
                    .text_color(name_color)
                    .child(node.operator.clone()),
            );
        if let Some(max_severity) = node.warnings.iter().map(|warning| warning.severity).max() {
            let color = severity_color(max_severity, theme);
            let icon = if max_severity == Severity::Info {
                Lucide::Info
            } else {
                Lucide::TriangleAlert
            };
            top_row = top_row.child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.0 * zoom))
                    .bg(color.opacity(0.14))
                    .child(
                        Icon::from(icon)
                            .with_size(warning_icon_size)
                            .text_color(color),
                    ),
            );
        }

        let mut content = v_flex()
            .size_full()
            .min_w_0()
            .justify_between()
            .child(top_row);
        if zoom >= 0.5
            && let Some(target) = node_target(node)
        {
            content = content.child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_size(target_size)
                    .text_color(theme.muted_foreground)
                    .child(target),
            );
        }
        let heat_pill = h_flex()
            .flex_shrink_0()
            .items_center()
            .h(px(17.0 * zoom))
            .px(px(6.0 * zoom))
            .rounded_full()
            .bg(heat.opacity(0.14))
            .border_1()
            .border_color(heat.opacity(0.32))
            .text_size(pill_size)
            .font_medium()
            .text_color(heat)
            .whitespace_nowrap()
            .child(heat_label);
        content = content.child(
            h_flex()
                .w_full()
                .min_w_0()
                .items_center()
                .justify_between()
                .gap(px(4.0 * zoom))
                .child(heat_pill),
        );

        let select_entity = entity;
        let select_focus = focus_handle;
        div()
            .id(("plan-card", node_id.0))
            .test_support()
            .debug_selector(move || format!("plan-card-{}", node_id.0))
            .absolute()
            .left(px(screen_x))
            .top(px(screen_y))
            .w(px(PLAN_CARD_W * zoom))
            .h(px(PLAN_CARD_H * zoom))
            .min_w_0()
            .overflow_hidden()
            .rounded(px(GRAPH_CARD_RADIUS * zoom))
            .bg(card_bg)
            .border(border_width)
            .border_color(border_color)
            .p(px(8.0 * zoom))
            .flex()
            .flex_col()
            .cursor_pointer()
            .when(never_executed, |this| this.opacity(0.55))
            .hover(move |this| {
                if is_selected {
                    this
                } else {
                    this.border_color(hover_border)
                }
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, window, cx| {
                select_focus.focus(window, cx);
                let _ = select_entity.update(cx, |this, cx| this.select_node(node_id, cx));
            })
            .child(content)
            .into_any_element()
    }

    fn render_tree(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if self.visible.is_empty() {
            return v_flex()
                .id("plan-tree-empty")
                .debug_selector(|| "plan-tree-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    div().text_sm().text_color(theme.muted_foreground).child(
                        "No operator tree available. Switch to Raw to inspect the plan output.",
                    ),
                )
                .into_any_element();
        }

        let plan = self.plan.clone();
        let visible = Rc::new(self.visible.clone());
        let collapsed = self.collapsed.clone();
        let selected = self.selected;
        let entity = cx.entity().downgrade();
        let focus_handle = self.focus_handle.clone();
        let item_count = visible.len();

        uniform_list("plan-rows", item_count, move |range, _window, cx| {
            let theme = cx.theme().clone();
            range
                .filter_map(|index| {
                    let id = *visible.get(index)?;
                    let node = plan.node(id)?;
                    Some(render_plan_row(
                        plan.as_ref(),
                        node,
                        selected,
                        &collapsed,
                        entity.clone(),
                        focus_handle.clone(),
                        &theme,
                    ))
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    fn render_inspector(&self, theme: &Theme) -> AnyElement {
        let mut content = v_flex()
            .id("plan-inspector")
            .debug_selector(|| "plan-inspector".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .gap_2()
            .p_3()
            .bg(theme.background);

        if let Some(node) = self.selected.and_then(|id| self.plan.node(id)) {
            content = content.child(render_node_header(node, theme));
            if node.parallel {
                content = content.child(parallel_note(theme));
            }
            if !node.warnings.is_empty() {
                content = content.child(warning_section("Warnings", &node.warnings, theme));
            }
            if let Some(metrics) = render_metrics(node, theme) {
                content = content.child(metrics);
            }
            if let Some(details) = render_details(node, theme) {
                content = content.child(details);
            }
            if let Some(io) = render_io(node, theme) {
                content = content.child(io);
            }
        } else {
            content = content.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Select a node to inspect"),
            );
        }

        if !self.plan.warnings.is_empty() {
            content = content.child(warning_section("Plan warnings", &self.plan.warnings, theme));
        }

        content.into_any_element()
    }

    fn render_raw(&self, theme: &Theme) -> AnyElement {
        let Some(editor) = self.raw_editor.as_ref() else {
            return v_flex()
                .id("plan-raw-view")
                .debug_selector(|| "plan-raw-view".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Preparing raw plan…"),
                )
                .into_any_element();
        };
        div()
            .id("plan-raw-view")
            .debug_selector(|| "plan-raw-view".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .p_2()
            .child(
                Editor::new(editor)
                    .bordered(false)
                    .readonly(true)
                    .h(relative(1.)),
            )
            .into_any_element()
    }
}

impl Focusable for PlanView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PlanView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.mode == PlanMode::Raw {
            self.ensure_raw_editor(window, cx);
        }
        let theme = cx.theme().clone();
        let mut root = v_flex()
            .id("plan-view")
            .debug_selector(|| "plan-view".to_string())
            .key_context("PlanView")
            .track_focus(&self.focus_handle)
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(self.render_summary(&theme, cx));

        if self.plan.parse_error.is_some() {
            root = root.child(self.render_parse_error(&theme));
        }
        if !self.plan.missing_indexes.is_empty() {
            root = root.child(self.render_missing_indexes(&theme, cx));
        }
        let body: AnyElement = match self.mode {
            PlanMode::Raw => self.render_raw(&theme),
            PlanMode::Graph | PlanMode::Tree => self.render_visual_mode(&theme, cx),
        };
        root.child(div().flex_1().min_h_0().min_w_0().w_full().child(body))
    }
}

fn default_mode(plan: &ExecutionPlan) -> PlanMode {
    if plan.parse_error.is_some() || plan.nodes.is_empty() {
        PlanMode::Raw
    } else {
        PlanMode::Graph
    }
}

fn plan_uses_time(plan: &ExecutionPlan) -> bool {
    plan.nodes
        .iter()
        .any(|node| node.kind == NodeKind::Operator && node.time.is_some())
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

fn render_graph_zoom_controls(
    zoom: f32,
    entity: WeakEntity<PlanView>,
    theme: &Theme,
) -> AnyElement {
    let zoom = if zoom.is_finite() {
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    };
    let percent_label = format!("{:.0}%", zoom * 100.0);
    let out_entity = entity.clone();
    let reset_entity = entity.clone();
    let in_entity = entity.clone();
    let fit_entity = entity;
    h_flex()
        .id("plan-graph-zoom-controls")
        .test_support()
        .debug_selector(|| "plan-graph-zoom-controls".to_string())
        .absolute()
        .bottom(px(10.))
        .right(px(10.))
        .items_center()
        .gap(px(2.))
        .p(px(2.))
        .rounded(px(7.))
        .bg(theme.popover.opacity(0.94))
        .border_1()
        .border_color(theme.border)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(zoom_control_button(
            "plan-zoom-out",
            "−".to_string(),
            24.0,
            theme,
            move |_, _, cx| {
                let _ = out_entity.update(cx, |this, cx| {
                    this.zoom_graph_at_center(1.0 / GRAPH_ZOOM_STEP);
                    cx.notify();
                });
            },
        ))
        .child(zoom_control_button(
            "plan-zoom-reset",
            percent_label,
            44.0,
            theme,
            move |_, _, cx| {
                let _ = reset_entity.update(cx, |this, cx| {
                    this.reset_graph_zoom();
                    cx.notify();
                });
            },
        ))
        .child(zoom_control_button(
            "plan-zoom-in",
            "+".to_string(),
            24.0,
            theme,
            move |_, _, cx| {
                let _ = in_entity.update(cx, |this, cx| {
                    this.zoom_graph_at_center(GRAPH_ZOOM_STEP);
                    cx.notify();
                });
            },
        ))
        .child(zoom_control_button(
            "plan-zoom-fit",
            "Fit".to_string(),
            30.0,
            theme,
            move |_, _, cx| {
                let _ = fit_entity.update(cx, |this, cx| {
                    this.fit_graph_to_canvas();
                    cx.notify();
                });
            },
        ))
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

fn initial_selection(plan: &ExecutionPlan) -> Option<NodeId> {
    plan.bottlenecks
        .first()
        .map(|bottleneck| bottleneck.node_id)
        .or_else(|| plan.roots.first().copied())
}

fn severity_color(severity: Severity, theme: &Theme) -> Hsla {
    match severity {
        Severity::Critical => theme.danger,
        Severity::Warning => theme.warning,
        Severity::Info => theme.muted_foreground,
    }
}

fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Critical => "Critical",
        Severity::Warning => "Warning",
        Severity::Info => "Info",
    }
}

fn heat_color(pct: f32, theme: &Theme) -> Hsla {
    if !pct.is_finite() || pct < 10.0 {
        theme.muted_foreground
    } else if pct < 30.0 {
        theme.warning
    } else {
        theme.danger
    }
}

fn node_target(node: &PlanNode) -> Option<String> {
    match (node.relation.as_deref(), node.index.as_deref()) {
        (Some(relation), Some(index)) if !relation.is_empty() && !index.is_empty() => {
            Some(format!("{relation} ({index})"))
        }
        (Some(relation), _) if !relation.is_empty() => Some(relation.to_string()),
        (_, Some(index)) if !index.is_empty() => Some(index.to_string()),
        _ => None,
    }
}

fn missing_index_table(suggestion: &MissingIndex) -> String {
    let mut parts = Vec::new();
    if let Some(database) = suggestion
        .database
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        parts.push(database);
    }
    if let Some(schema) = suggestion
        .schema
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        parts.push(schema);
    }
    if !suggestion.table.is_empty() {
        parts.push(suggestion.table.as_str());
    }
    parts.join(".")
}

fn rows_badge_text(plan_mode: ExplainMode, node: &PlanNode) -> String {
    if plan_mode == ExplainMode::Actual
        && let Some(actual) = node.rows.actual_total
    {
        return format!(
            "{} → {}",
            format_rows(node.rows.estimated_total),
            format_rows(actual)
        );
    }
    if let Some(actual) = node.rows.actual_total {
        format_rows(actual)
    } else {
        format_rows(node.rows.estimated_total)
    }
}

fn render_plan_row(
    plan: &ExecutionPlan,
    node: &PlanNode,
    selected: Option<NodeId>,
    collapsed: &HashSet<NodeId>,
    entity: WeakEntity<PlanView>,
    focus_handle: FocusHandle,
    theme: &Theme,
) -> AnyElement {
    let node_id = node.id;
    let is_selected = selected == Some(node_id);
    let is_statement = node.kind == NodeKind::Statement;
    let has_children = !node.children.is_empty();
    let is_collapsed = collapsed.contains(&node_id);
    let is_hotspot = plan
        .bottlenecks
        .iter()
        .any(|bottleneck| bottleneck.node_id == node_id);
    let never_executed = node.rows.loops == Some(0.0);
    let hover_bg = theme.list_hover;
    let row_bg = if is_selected {
        theme.list_active
    } else if is_statement {
        theme.secondary.opacity(0.35)
    } else {
        theme.transparent
    };

    let mut row = h_flex()
        .id(("plan-row", node_id.0))
        .test_support()
        .debug_selector(move || format!("plan-row-{}", node_id.0))
        .h(ROW_HEIGHT)
        .w_full()
        .min_w_0()
        .items_center()
        .gap_1()
        .pr(px(8.))
        .pl(px(6.))
        .text_xs()
        .cursor_pointer()
        .bg(row_bg)
        .when(!is_selected, |this| {
            this.hover(move |this| this.bg(hover_bg))
        });

    let depth = usize::from(node.depth);
    if depth > 0 {
        let mut guides = h_flex().h(ROW_HEIGHT).flex_shrink_0().gap_0();
        for _ in 0..depth {
            guides = guides.child(
                div()
                    .w(px(12.))
                    .h(ROW_HEIGHT)
                    .flex_shrink_0()
                    .border_l_1()
                    .border_color(theme.border.opacity(0.4)),
            );
        }
        row = row.child(guides);
    }

    if has_children {
        let chevron_entity = entity.clone();
        let chevron = if is_collapsed {
            Lucide::ChevronRight
        } else {
            Lucide::ChevronDown
        };
        row = row.child(
            h_flex()
                .id(("plan-chevron", node_id.0))
                .test_support()
                .debug_selector(move || format!("plan-chevron-{}", node_id.0))
                .size(px(16.))
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = chevron_entity.update(cx, |this, cx| this.toggle_node(node_id, cx));
                })
                .child(
                    Icon::from(chevron)
                        .xsmall()
                        .text_color(theme.muted_foreground),
                ),
        );
    } else {
        row = row.child(div().size(px(16.)).flex_shrink_0());
    }

    let name_color = if is_statement {
        theme.muted_foreground
    } else if never_executed {
        theme.foreground.opacity(0.55)
    } else {
        theme.foreground
    };
    let mut label = h_flex().flex_1().min_w_0().items_center().gap_1p5().child(
        div()
            .flex_shrink_0()
            .max_w(px(220.))
            .truncate()
            .whitespace_nowrap()
            .when(is_selected || is_hotspot, |this| this.font_semibold())
            .when(is_statement, |this| this.font_medium())
            .text_color(name_color)
            .child(node.operator.clone()),
    );
    if let Some(target) = node_target(node) {
        let target_color = theme
            .muted_foreground
            .opacity(if never_executed { 0.5 } else { 0.9 });
        label = label.child(
            div()
                .min_w_0()
                .truncate()
                .whitespace_nowrap()
                .text_color(target_color)
                .child(target),
        );
    }
    row = row.child(label);

    if let Some(max_severity) = node.warnings.iter().map(|warning| warning.severity).max() {
        let color = severity_color(max_severity, theme);
        let icon = if max_severity == Severity::Info {
            Lucide::Info
        } else {
            Lucide::TriangleAlert
        };
        row = row.child(Icon::from(icon).xsmall().flex_shrink_0().text_color(color));
    }

    if !is_statement {
        let misestimate_severity = node
            .warnings
            .iter()
            .filter(|warning| warning.kind == WarningKind::RowMisestimate)
            .map(|warning| warning.severity)
            .max();
        let (badge_fg, badge_bg) = match misestimate_severity {
            Some(severity) => {
                let color = severity_color(severity, theme);
                (color, color.opacity(0.12))
            }
            None => (theme.muted_foreground, theme.secondary.opacity(0.35)),
        };
        row = row.child(
            div()
                .flex_shrink_0()
                .px(px(5.))
                .py(px(1.))
                .rounded(theme.radius)
                .bg(badge_bg)
                .text_color(badge_fg)
                .whitespace_nowrap()
                .child(rows_badge_text(plan.mode, node)),
        );
    }

    if is_statement {
        row = row.child(div().w(px(HEAT_BAR_WIDTH + 40.)).flex_shrink_0());
    } else {
        let pct = node.cost.pct;
        let color = heat_color(pct, theme);
        let fraction = if pct.is_finite() {
            (pct / 100.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        row = row.child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_1p5()
                .child(
                    h_flex()
                        .w(px(HEAT_BAR_WIDTH))
                        .h(px(4.))
                        .rounded_full()
                        .overflow_hidden()
                        .bg(theme.border.opacity(0.55))
                        .child(
                            div()
                                .h(px(4.))
                                .w(px(HEAT_BAR_WIDTH * fraction))
                                .rounded_full()
                                .bg(color),
                        ),
                )
                .child(
                    div()
                        .w(px(34.))
                        .text_right()
                        .whitespace_nowrap()
                        .text_color(color)
                        .child(format_pct(pct)),
                ),
        );
    }

    let select_entity = entity.clone();
    let select_focus = focus_handle.clone();
    row.on_click(move |_, window, cx| {
        select_focus.focus(window, cx);
        let _ = select_entity.update(cx, |this, cx| this.select_node(node_id, cx));
    })
    .into_any_element()
}

fn render_node_header(node: &PlanNode, theme: &Theme) -> AnyElement {
    let mut header = v_flex().w_full().min_w_0().gap_1().child(
        h_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(node.operator.clone()),
            )
            .when(node.kind == NodeKind::Statement, |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .px(px(5.))
                        .py(px(1.))
                        .rounded(theme.radius)
                        .bg(theme.secondary.opacity(0.6))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Statement"),
                )
            }),
    );

    if let Some(logical) = node.logical_op.as_deref()
        && logical != node.operator
    {
        header = header.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("Logical: {logical}")),
        );
    }
    if let Some(relation) = node
        .relation
        .as_deref()
        .filter(|relation| !relation.is_empty())
    {
        let object = match node.schema.as_deref().filter(|schema| !schema.is_empty()) {
            Some(schema) => format!("{schema}.{relation}"),
            None => relation.to_string(),
        };
        header = header.child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(object),
        );
    }
    if let Some(index) = node.index.as_deref().filter(|index| !index.is_empty()) {
        header = header.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("Index: {index}")),
        );
    }
    if let Some(alias) = node.alias.as_deref().filter(|alias| !alias.is_empty()) {
        header = header.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("Alias: {alias}")),
        );
    }
    if node.kind == NodeKind::Statement
        && node.logical_op.is_none()
        && node.relation.is_none()
        && node.index.is_none()
        && node.alias.is_none()
    {
        header = header.child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Statement"),
        );
    }
    header.into_any_element()
}

fn parallel_note(theme: &Theme) -> AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .gap_2()
        .p_2()
        .rounded(theme.radius)
        .bg(theme.primary.opacity(0.08))
        .child(
            Icon::from(Lucide::Info)
                .xsmall()
                .flex_shrink_0()
                .text_color(theme.primary),
        )
        .child(
            div()
                .min_w_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Parallel node — exclusive time is approximate."),
        )
        .into_any_element()
}

fn inspector_section(theme: &Theme, title: &str) -> gpui_kit::Div {
    v_flex()
        .w_full()
        .min_w_0()
        .gap_1()
        .p_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.25))
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(title.to_string()),
        )
}

fn metric_row(theme: &Theme, label: &str, value: &str) -> AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_2()
        .text_xs()
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.muted_foreground)
                .child(label.to_string()),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_right()
                .font_medium()
                .text_color(theme.foreground)
                .child(value.to_string()),
        )
        .into_any_element()
}

fn render_metrics(node: &PlanNode, theme: &Theme) -> Option<AnyElement> {
    let mut rows: Vec<(String, String)> = Vec::new();
    if let Some(time) = &node.time {
        rows.push((
            "Exclusive time".to_string(),
            format!("{} ({:.1}%)", format_ms(time.exclusive_ms), time.pct),
        ));
        rows.push(("Total time".to_string(), format_ms(time.total_ms)));
    }
    if let Some(cost) = node.cost.exclusive {
        rows.push(("Exclusive cost".to_string(), format_cost(cost)));
    }
    if let Some(cost) = node.cost.total {
        rows.push(("Total cost".to_string(), format_cost(cost)));
    }
    if node.rows.estimated_total != 0.0
        || node.rows.actual_total.is_some()
        || node.rows.loops.is_some()
        || node.rows.scanned.is_some()
        || node.rows.removed_by_filter.is_some()
    {
        rows.push((
            "Estimated rows".to_string(),
            format_rows(node.rows.estimated_total),
        ));
    }
    if let Some(actual) = node.rows.actual_total {
        rows.push(("Actual rows".to_string(), format_rows(actual)));
    }
    if let Some(loops) = node.rows.loops {
        rows.push(("Loops".to_string(), format_rows(loops)));
    }
    if let Some(scanned) = node.rows.scanned {
        rows.push(("Scanned".to_string(), format_rows(scanned)));
    }
    if let Some(removed) = node.rows.removed_by_filter {
        rows.push(("Removed by filter".to_string(), format_rows(removed)));
    }
    if rows.is_empty() {
        return None;
    }
    let mut section = inspector_section(theme, "Metrics");
    for (label, value) in rows {
        section = section.child(metric_row(theme, &label, &value));
    }
    Some(section.into_any_element())
}

fn render_details(node: &PlanNode, theme: &Theme) -> Option<AnyElement> {
    const ORDER: [DetailKind; 7] = [
        DetailKind::Filter,
        DetailKind::IndexCond,
        DetailKind::JoinCond,
        DetailKind::SortKey,
        DetailKind::GroupKey,
        DetailKind::Output,
        DetailKind::Other,
    ];
    let mut section = inspector_section(theme, "Predicates & Keys");
    let mut any = false;
    for kind in ORDER {
        for detail in node
            .details
            .iter()
            .filter(|detail| detail.kind == kind && !detail.value.trim().is_empty())
        {
            any = true;
            section = section.child(render_detail(detail, theme));
        }
    }
    any.then(|| section.into_any_element())
}

fn render_detail(detail: &PlanDetail, theme: &Theme) -> AnyElement {
    v_flex()
        .w_full()
        .min_w_0()
        .gap_0p5()
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(detail.label.clone()),
        )
        .child(
            div()
                .w_full()
                .min_w_0()
                .text_xs()
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.foreground)
                .child(detail.value.clone()),
        )
        .into_any_element()
}

fn render_io(node: &PlanNode, theme: &Theme) -> Option<AnyElement> {
    let io: &PlanIo = node.io.as_ref()?;
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut push = |label: &str, value: Option<u64>| {
        if let Some(value) = value.filter(|value| *value > 0) {
            rows.push((label.to_string(), format_integer(value)));
        }
    };
    push("Shared hit", io.hit);
    push("Shared read", io.read);
    push("Shared dirtied", io.dirtied);
    push("Shared written", io.written);
    push("Temp read", io.temp_read);
    push("Temp written", io.temp_written);
    if rows.is_empty() {
        return None;
    }
    let mut section = inspector_section(theme, "I/O & Buffers");
    for (label, value) in rows {
        section = section.child(metric_row(theme, &label, &value));
    }
    Some(section.into_any_element())
}

fn warning_section(title: &str, warnings: &[PlanWarning], theme: &Theme) -> AnyElement {
    let mut section = v_flex().w_full().min_w_0().gap_1().child(
        div()
            .text_xs()
            .font_semibold()
            .text_color(theme.muted_foreground)
            .child(title.to_string()),
    );
    for warning in warnings {
        let color = severity_color(warning.severity, theme);
        let icon = if warning.severity == Severity::Info {
            Lucide::Info
        } else {
            Lucide::TriangleAlert
        };
        section = section.child(
            h_flex()
                .w_full()
                .min_w_0()
                .items_start()
                .gap_2()
                .p_2()
                .rounded(theme.radius)
                .bg(color.opacity(0.08))
                .border_1()
                .border_color(color.opacity(0.30))
                .child(Icon::from(icon).xsmall().flex_shrink_0().text_color(color))
                .child(
                    v_flex()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(color)
                                .child(severity_label(warning.severity).to_string()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.foreground)
                                .child(warning.message.clone()),
                        ),
                ),
        );
    }
    section.into_any_element()
}

fn trim_decimal(mut text: String) -> String {
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    text
}

fn format_ms(ms: f64) -> String {
    if !ms.is_finite() {
        return "—".to_string();
    }
    if ms >= 100.0 {
        format!("{ms:.0} ms")
    } else if ms >= 0.1 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.2} ms")
    }
}

fn format_cost(value: f64) -> String {
    if !value.is_finite() {
        return "—".to_string();
    }
    let abs = value.abs();
    if abs >= 1000.0 {
        format!("{value:.0}")
    } else if abs >= 10.0 {
        trim_decimal(format!("{value:.1}"))
    } else if abs >= 0.01 {
        trim_decimal(format!("{value:.2}"))
    } else {
        trim_decimal(format!("{value:.4}"))
    }
}

fn format_rows(value: f64) -> String {
    if !value.is_finite() {
        return "—".to_string();
    }
    let abs = value.abs();
    if abs >= 1_000_000_000.0 {
        format!(
            "{}B",
            trim_decimal(format!("{:.1}", value / 1_000_000_000.0))
        )
    } else if abs >= 1_000_000.0 {
        format!("{}M", trim_decimal(format!("{:.1}", value / 1_000_000.0)))
    } else if abs >= 10_000.0 {
        format!("{:.0}k", value / 1_000.0)
    } else if abs >= 1_000.0 {
        format!("{}k", trim_decimal(format!("{:.1}", value / 1_000.0)))
    } else if value.fract().abs() < 0.05 {
        format!("{value:.0}")
    } else {
        trim_decimal(format!("{value:.1}"))
    }
}

fn format_pct(pct: f32) -> String {
    if !pct.is_finite() {
        return "0%".to_string();
    }
    format!("{:.0}%", pct.clamp(0.0, 100.0))
}

fn format_impact_pct(value: f64) -> String {
    if !value.is_finite() {
        return "0%".to_string();
    }
    format!("{:.0}%", value.clamp(0.0, 100.0))
}

fn format_integer(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    use gpui_kit::component::ActiveTheme as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Bounds, Entity, ScrollDelta, TestAppContext, VisualTestContext, point, px,
    };
    use kestrel_core::{Dialect, ExecutionPlan, ExplainMode, MissingIndex, NodeId, PlanFormat};

    use super::{
        PlanMode, PlanView, format_cost, format_ms, format_rows, heat_color, initial_selection,
    };
    use crate::graph::viewport::Viewport;

    fn sample_plan() -> ExecutionPlan {
        let json = r#"[
          {
            "Plan": {
              "Node Type": "Hash Join",
              "Startup Cost": 1.0,
              "Total Cost": 100.0,
              "Plan Rows": 10,
              "Actual Rows": 10,
              "Actual Loops": 1,
              "Actual Total Time": 10.0,
              "Plans": [
                {
                  "Node Type": "Seq Scan",
                  "Parent Relationship": "Outer",
                  "Relation Name": "orders",
                  "Startup Cost": 0.0,
                  "Total Cost": 80.0,
                  "Plan Rows": 1000,
                  "Actual Rows": 10,
                  "Actual Loops": 1,
                  "Actual Total Time": 8.0,
                  "Filter": "(status = 'open')"
                },
                {
                  "Node Type": "Index Scan",
                  "Parent Relationship": "Inner",
                  "Relation Name": "customers",
                  "Index Name": "idx_customers_id",
                  "Startup Cost": 0.0,
                  "Total Cost": 10.0,
                  "Plan Rows": 10,
                  "Actual Rows": 10,
                  "Actual Loops": 1,
                  "Actual Total Time": 1.0
                }
              ]
            }
          }
        ]"#;
        let mut plan = kestrel_core::parse_postgres_plan(json).expect("sample plan parses");
        plan.raw_plan = r#"[{"Plan":{"Node Type":"Hash Join"}}]"#.to_string();
        plan
    }

    fn build_plan_view(
        cx: &mut TestAppContext,
        plan: ExecutionPlan,
    ) -> (Entity<PlanView>, &mut VisualTestContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let plan = Arc::new(plan);
        let captured: Rc<RefCell<Option<Entity<PlanView>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| PlanView::new(plan.clone(), window, cx));
            *capture.borrow_mut() = Some(view.clone());
            gpui_kit::component::Root::new(view, window, cx)
        });
        let view = captured.borrow_mut().take().expect("plan view built");
        (view, vcx)
    }

    #[test]
    fn formatting_helpers_are_compact() {
        assert_eq!(format_ms(14.2), "14.2 ms");
        assert_eq!(format_ms(0.8), "0.8 ms");
        assert_eq!(format_ms(1234.0), "1234 ms");
        assert_eq!(format_cost(412.5), "412.5");
        assert_eq!(format_cost(42.0), "42");
        assert_eq!(format_rows(1234.0), "1.2k");
        assert_eq!(format_rows(120_000.0), "120k");
        assert_eq!(format_rows(12.0), "12");
    }

    #[test]
    fn initial_selection_prefers_the_first_bottleneck() {
        let plan = sample_plan();
        let expected = plan
            .bottlenecks
            .first()
            .map(|bottleneck| bottleneck.node_id);
        assert_eq!(initial_selection(&plan), expected);
        assert_eq!(expected, Some(NodeId(1)));
    }

    #[gpui_kit::test]
    fn default_mode_is_graph_and_graph_canvas_renders(cx: &mut TestAppContext) {
        let (view, vcx) = build_plan_view(cx, sample_plan());
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Graph);
        assert!(!view.read_with(vcx, |view, _| view.show_raw()));
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-graph").is_some());
        assert!(vcx.debug_bounds("plan-graph-canvas").is_some());
        assert!(vcx.debug_bounds("plan-tree").is_none());
        assert!(vcx.debug_bounds("plan-inspector").is_some());
    }

    #[gpui_kit::test]
    fn clicking_bottleneck_pill_expands_collapsed_ancestor_and_selects_target(
        cx: &mut TestAppContext,
    ) {
        let plan = sample_plan();
        let (view, vcx) = build_plan_view(cx, plan.clone());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("plan-toggle-tree", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Tree);

        let root = NodeId(0);
        let target = plan
            .bottlenecks
            .first()
            .map(|bottleneck| bottleneck.node_id)
            .expect("plan has a bottleneck");
        assert_ne!(target, root);
        view.update(vcx, |view, cx| {
            view.selected = Some(root);
            view.collapsed.insert(root);
            view.rebuild_visible();
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(!view.read_with(vcx, |view, _| view.visible_nodes().contains(&target)));
        assert!(view.read_with(vcx, |view, _| view.collapsed.contains(&root)));

        vcx.update(|window, cx| window.click(("plan-bottleneck", 0usize), cx));
        vcx.run_until_parked();
        assert!(!view.read_with(vcx, |view, _| view.collapsed.contains(&root)));
        assert!(view.read_with(vcx, |view, _| view.visible_nodes().contains(&target)));
        assert_eq!(view.read_with(vcx, |view, _| view.selected()), Some(target));
    }

    #[gpui_kit::test]
    fn collapsing_a_node_hides_selected_descendant_and_selects_collapsed_node(
        cx: &mut TestAppContext,
    ) {
        let plan = sample_plan();
        let (view, vcx) = build_plan_view(cx, plan);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("plan-toggle-tree", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Tree);
        let root = NodeId(0);
        let child = NodeId(1);
        view.update(vcx, |view, cx| {
            view.selected = Some(child);
            view.toggle_node(root, cx);
        });
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.selected()), Some(root));
        assert!(!view.read_with(vcx, |view, _| view.visible_nodes().contains(&child)));
        assert!(view.read_with(vcx, |view, _| view.collapsed.contains(&root)));
    }

    #[gpui_kit::test]
    fn clicking_bottleneck_pill_from_raw_mode_returns_to_graph_and_selects_target(
        cx: &mut TestAppContext,
    ) {
        let plan = sample_plan();
        let target = plan
            .bottlenecks
            .first()
            .map(|bottleneck| bottleneck.node_id)
            .expect("plan has a bottleneck");
        let (view, vcx) = build_plan_view(cx, plan);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("plan-toggle-raw", cx));
        vcx.run_until_parked();
        assert!(view.read_with(vcx, |view, _| view.show_raw()));
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(("plan-bottleneck", 0usize), cx));
        vcx.run_until_parked();
        assert!(!view.read_with(vcx, |view, _| view.show_raw()));
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Graph);
        assert_eq!(view.read_with(vcx, |view, _| view.selected()), Some(target));
    }

    #[gpui_kit::test]
    fn switching_between_graph_tree_and_raw_preserves_last_visual_mode(cx: &mut TestAppContext) {
        let plan = sample_plan();
        let target = plan
            .bottlenecks
            .first()
            .map(|bottleneck| bottleneck.node_id)
            .expect("plan has a bottleneck");
        let (view, vcx) = build_plan_view(cx, plan);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();

        vcx.update(|window, cx| window.click("plan-toggle-tree", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Tree);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-tree").is_some());
        assert!(vcx.debug_bounds("plan-graph").is_none());

        vcx.update(|window, cx| window.click("plan-toggle-graph", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Graph);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-graph").is_some());
        assert!(vcx.debug_bounds("plan-tree").is_none());

        vcx.update(|window, cx| window.click("plan-toggle-raw", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Raw);
        assert!(view.read_with(vcx, |view, _| view.show_raw()));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-raw-view").is_some());

        vcx.update(|window, cx| window.click(("plan-bottleneck", 0usize), cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Graph);
        assert_eq!(view.read_with(vcx, |view, _| view.selected()), Some(target));

        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("plan-toggle-tree", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Tree);
        vcx.update(|window, cx| window.click("plan-toggle-raw", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Raw);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click(("plan-bottleneck", 0usize), cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Tree);
        assert!(!view.read_with(vcx, |view, _| view.show_raw()));
        assert_eq!(view.read_with(vcx, |view, _| view.selected()), Some(target));
    }

    #[gpui_kit::test]
    fn bottleneck_pill_click_in_graph_selects_and_centers_target(cx: &mut TestAppContext) {
        let plan = sample_plan();
        let target = plan
            .bottlenecks
            .first()
            .map(|bottleneck| bottleneck.node_id)
            .expect("plan has a bottleneck");
        let root = NodeId(0);
        assert_ne!(target, root);
        let (view, vcx) = build_plan_view(cx, plan);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        view.update(vcx, |view, cx| {
            view.selected = Some(root);
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));

        vcx.update(|window, cx| window.click(("plan-bottleneck", 0usize), cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Graph);
        assert_eq!(view.read_with(vcx, |view, _| view.selected()), Some(target));

        let (viewport, world_center, view_w, view_h) = view.read_with(vcx, |view, _| {
            let position = view
                .graph_layout
                .node(target)
                .copied()
                .expect("target card is laid out");
            let (world_x, world_y) = position.center();
            let bounds = view.graph_bounds.get();
            (
                view.viewport,
                (world_x, world_y),
                bounds.size.width.as_f32(),
                bounds.size.height.as_f32(),
            )
        });
        assert!(view_w > 0.0 && view_h > 0.0);
        let (sx, sy) = viewport.to_screen(world_center.0, world_center.1);
        assert!(
            (sx - view_w * 0.5).abs() < 0.5,
            "target screen x {sx} should be centered in {view_w}"
        );
        assert!(
            (sy - view_h * 0.5).abs() < 0.5,
            "target screen y {sy} should be centered in {view_h}"
        );
    }

    #[gpui_kit::test]
    fn clicking_graph_card_selects_node_without_starting_a_pan(cx: &mut TestAppContext) {
        let plan = sample_plan();
        let root = NodeId(0);
        let target = plan
            .bottlenecks
            .first()
            .map(|bottleneck| bottleneck.node_id)
            .expect("plan has a bottleneck");
        let (view, vcx) = build_plan_view(cx, plan);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        view.update(vcx, |view, cx| {
            view.selected = Some(root);
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        let pan_before = view.read_with(vcx, |view, _| (view.viewport.pan_x, view.viewport.pan_y));

        vcx.update(|window, cx| window.click(("plan-card", target.0), cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.selected()), Some(target));
        let pan_after = view.read_with(vcx, |view, _| (view.viewport.pan_x, view.viewport.pan_y));
        assert_eq!(pan_before, pan_after);
        assert!(view.read_with(vcx, |view, _| view.pan_drag.is_none()));
    }

    #[gpui_kit::test]
    fn copy_raw_writes_exact_raw_plan_to_clipboard(cx: &mut TestAppContext) {
        let plan = sample_plan();
        let raw = plan.raw_plan.clone();
        let (view, vcx) = build_plan_view(cx, plan.clone());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("plan-copy-raw", cx));
        vcx.run_until_parked();
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some(raw.as_str()));
        assert_ne!(raw, kestrel_core::pretty_raw(&plan));
        assert!(view.read_with(vcx, |view, _| view.plan.raw_plan == raw));
    }

    #[gpui_kit::test]
    fn missing_index_banner_expands_and_copies_sql_without_an_execute_action(
        cx: &mut TestAppContext,
    ) {
        let mut plan = sample_plan();
        plan.missing_indexes = vec![MissingIndex {
            impact_pct: 87.0,
            database: None,
            schema: Some("dbo".to_string()),
            table: "orders".to_string(),
            equality: vec!["status".to_string()],
            inequality: Vec::new(),
            include: Vec::new(),
            create_sql: "CREATE NONCLUSTERED INDEX ix_orders_status ON dbo.orders (status)"
                .to_string(),
        }];
        let sql = plan.missing_indexes[0].create_sql.clone();
        let (view, vcx) = build_plan_view(cx, plan);
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-missing-index-banner").is_some());
        assert!(!view.read_with(vcx, |view, _| view.missing_open));

        vcx.update(|window, cx| window.click("plan-missing-index-toggle", cx));
        vcx.run_until_parked();
        assert!(view.read_with(vcx, |view, _| view.missing_open));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-missing-index-banner").is_some());
        assert!(vcx.update(|window, _| window.try_find("sql-execute").is_none()));
        assert!(vcx.update(|window, _| window.try_find("plan-execute").is_none()));

        vcx.update(|window, cx| window.click(("plan-missing-index-copy", 0usize), cx));
        vcx.run_until_parked();
        let clipboard = vcx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(clipboard.as_deref(), Some(sql.as_str()));
    }

    #[gpui_kit::test]
    fn parse_error_plan_opens_raw_view_and_switches_back_to_tree(cx: &mut TestAppContext) {
        let plan = kestrel_core::raw_only_plan(
            "[{\"Plan\":{\"Node Type\":\"Seq Scan\"}}]".to_string(),
            PlanFormat::Json,
            Dialect::Postgres,
            ExplainMode::Estimated,
            "unsupported plan shape".to_string(),
        );
        let (view, vcx) = build_plan_view(cx, plan);
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Raw);
        assert!(view.read_with(vcx, |view, _| view.show_raw()));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-raw-view").is_some());
        assert!(vcx.debug_bounds("plan-parse-error").is_some());

        vcx.update(|window, cx| window.click("plan-toggle-tree", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Tree);
        assert!(!view.read_with(vcx, |view, _| view.show_raw()));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-tree-empty").is_some());

        vcx.update(|window, cx| window.click("plan-toggle-raw", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Raw);
        assert!(view.read_with(vcx, |view, _| view.show_raw()));
        vcx.update(|window, cx| window.render_frame(cx));
        assert!(vcx.debug_bounds("plan-raw-view").is_some());
        assert!(view.read_with(vcx, |view, _| view.raw_editor.is_some()));
    }

    #[gpui_kit::test]
    fn empty_plan_defaults_to_raw_mode(cx: &mut TestAppContext) {
        let mut plan = sample_plan();
        plan.nodes.clear();
        plan.roots.clear();
        plan.bottlenecks.clear();
        plan.parse_error = None;
        let (view, vcx) = build_plan_view(cx, plan);
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Raw);
        assert!(view.read_with(vcx, |view, _| view.show_raw()));
    }

    #[gpui_kit::test]
    fn heat_color_thresholds_match_bottleneck_severities(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let theme = cx.update(|cx| cx.theme().clone());
        assert_eq!(heat_color(9.9, &theme), theme.muted_foreground);
        assert_eq!(heat_color(10.0, &theme), theme.warning);
        assert_eq!(heat_color(29.9, &theme), theme.warning);
        assert_eq!(heat_color(30.0, &theme), theme.danger);
    }

    #[gpui_kit::test]
    fn graph_keyboard_navigation_moves_between_parent_children_and_siblings(
        cx: &mut TestAppContext,
    ) {
        let plan = sample_plan();
        let (view, vcx) = build_plan_view(cx, plan);
        let focus = view.read_with(vcx, |view, _| view.focus_handle.clone());
        vcx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.selected = Some(NodeId(0));
                cx.notify();
            });
            window.activate_window();
            focus.focus(window, cx);
            window.render_frame(cx);
        });
        vcx.run_until_parked();

        vcx.update(|window, cx| window.press("right", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(1))
        );

        vcx.update(|window, cx| window.press("down", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(2))
        );

        vcx.update(|window, cx| window.press("up", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(1))
        );

        vcx.update(|window, cx| window.press("left", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(0))
        );

        // The root has no siblings, so Down falls back to a vertically adjacent node.
        vcx.update(|window, cx| window.press("down", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(2))
        );
    }

    #[gpui_kit::test]
    fn dragging_graph_canvas_pans_viewport(cx: &mut TestAppContext) {
        let (view, vcx) = build_plan_view(cx, sample_plan());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        let bounds = vcx
            .debug_bounds("plan-graph-canvas")
            .expect("graph canvas is rendered");
        let from = point(bounds.origin.x + px(8.0), bounds.origin.y + px(8.0));
        let to = point(from.x + px(60.0), from.y + px(40.0));
        let pan_before = view.read_with(vcx, |view, _| (view.viewport.pan_x, view.viewport.pan_y));
        vcx.update(|window, cx| window.drag(from, to, cx));
        vcx.run_until_parked();
        let pan_after = view.read_with(vcx, |view, _| (view.viewport.pan_x, view.viewport.pan_y));
        assert!(
            (pan_after.0 - pan_before.0 - 60.0).abs() < 1.0,
            "drag dx should pan horizontally: before={pan_before:?}, after={pan_after:?}"
        );
        assert!(
            (pan_after.1 - pan_before.1 - 40.0).abs() < 1.0,
            "drag dy should pan vertically: before={pan_before:?}, after={pan_after:?}"
        );
        assert!(view.read_with(vcx, |view, _| view.pan_drag.is_none()));
    }

    #[gpui_kit::test]
    fn scroll_wheel_pans_in_scroll_direction(cx: &mut TestAppContext) {
        let (view, vcx) = build_plan_view(cx, sample_plan());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        let pan_before = view.read_with(vcx, |view, _| (view.viewport.pan_x, view.viewport.pan_y));
        vcx.update(|window, cx| {
            window.scroll(
                "plan-graph-canvas",
                ScrollDelta::Pixels(point(px(30.0), px(20.0))),
                cx,
            );
        });
        vcx.run_until_parked();
        let pan_after = view.read_with(vcx, |view, _| (view.viewport.pan_x, view.viewport.pan_y));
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
        let (view, vcx) = build_plan_view(cx, sample_plan());
        view.update(vcx, |view, cx| {
            view.graph_bounds.set(Bounds::default());
            view.pending_fit = true;
            view.viewport = Viewport::default();
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        let fit_callbacks = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert!(
            fit_callbacks >= 1,
            "auto-fit during prepaint must schedule a follow-up repaint"
        );
        assert!(!view.read_with(vcx, |view, _| view.pending_fit));
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vcx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "the settled frame must not keep scheduling repaints"
        );

        view.update(vcx, |view, cx| {
            view.graph_bounds.set(Bounds::default());
            cx.notify();
        });
        vcx.update(|window, cx| window.render_frame(cx));
        let bounds_callbacks = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert!(
            bounds_callbacks >= 1,
            "a graph bounds change must schedule a repaint"
        );
        vcx.update(|window, cx| window.render_frame(cx));
        assert_eq!(
            vcx.update(|window, cx| window.simulate_next_frame(cx)),
            0,
            "unchanged bounds must not keep scheduling repaints"
        );
    }

    #[gpui_kit::test]
    fn graph_zoom_controls_change_zoom_and_fit_to_canvas(cx: &mut TestAppContext) {
        let (view, vcx) = build_plan_view(cx, sample_plan());
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.render_frame(cx));
        let fitted_zoom = view.read_with(vcx, |view, _| view.viewport.zoom);
        assert!((0.2..=1.25).contains(&fitted_zoom));

        vcx.update(|window, cx| window.click("plan-zoom-in", cx));
        vcx.run_until_parked();
        assert!(
            view.read_with(vcx, |view, _| view.viewport.zoom) > fitted_zoom,
            "zoom in control should increase zoom"
        );

        vcx.update(|window, cx| window.click("plan-zoom-fit", cx));
        vcx.run_until_parked();
        let refit_zoom = view.read_with(vcx, |view, _| view.viewport.zoom);
        assert!((refit_zoom - fitted_zoom).abs() < 1e-4);

        vcx.update(|window, cx| window.click("plan-zoom-reset", cx));
        vcx.run_until_parked();
        assert!(
            (view.read_with(vcx, |view, _| view.viewport.zoom) - 1.0).abs() < 1e-4,
            "100% control should reset zoom to 1.0"
        );
    }

    #[gpui_kit::test]
    fn keyboard_navigation_moves_selection_and_collapses_expands(cx: &mut TestAppContext) {
        let plan = sample_plan();
        let (view, vcx) = build_plan_view(cx, plan);
        vcx.update(|window, cx| window.render_frame(cx));
        vcx.update(|window, cx| window.click("plan-toggle-tree", cx));
        vcx.run_until_parked();
        assert_eq!(view.read_with(vcx, |view, _| view.mode()), PlanMode::Tree);
        let focus = view.read_with(vcx, |view, _| view.focus_handle.clone());
        vcx.update(|window, cx| {
            view.update(cx, |view, cx| {
                view.selected = Some(NodeId(0));
                cx.notify();
            });
            window.activate_window();
            focus.focus(window, cx);
            window.render_frame(cx);
        });
        vcx.run_until_parked();

        vcx.update(|window, cx| window.press("down", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(1))
        );

        vcx.update(|window, cx| window.press("left", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(0))
        );

        vcx.update(|window, cx| window.press("left", cx));
        vcx.run_until_parked();
        assert!(view.read_with(vcx, |view, _| view.collapsed.contains(&NodeId(0))));
        assert_eq!(
            view.read_with(vcx, |view, _| view.visible_nodes().to_vec()),
            vec![NodeId(0)]
        );

        vcx.update(|window, cx| window.press("right", cx));
        vcx.run_until_parked();
        assert!(!view.read_with(vcx, |view, _| view.collapsed.contains(&NodeId(0))));
        assert!(view.read_with(vcx, |view, _| view.visible_nodes().len() > 1));
        vcx.update(|window, cx| window.press("right", cx));
        vcx.run_until_parked();
        assert_eq!(
            view.read_with(vcx, |view, _| view.selected()),
            Some(NodeId(1))
        );
    }
}
