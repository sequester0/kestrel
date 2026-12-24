//! Deterministic, iterative graph layout for execution plans.
//!
//! SQL Server Management Studio draws execution plans as right-to-left data-flow diagrams: the
//! root operator sits on the left, leaf scans sit on the right, and arrows point left from each
//! child into its parent. This module computes positions and edge metadata without GPUI so the
//! layout can be unit-tested directly.

use std::collections::{HashMap, HashSet};

use kestrel_core::{ExecutionPlan, NodeId, PlanNode, Severity};

/// Width of one operator card in world units.
pub const PLAN_CARD_W: f32 = 210.0;
/// Height of one operator card in world units.
pub const PLAN_CARD_H: f32 = 76.0;
/// Horizontal gap between depth columns.
pub const PLAN_COL_GAP: f32 = 70.0;
/// Vertical gap between successive leaf rows.
pub const PLAN_ROW_GAP: f32 = 22.0;
/// Extra vertical gap separating adjacent root subtrees.
pub const PLAN_ROOT_GAP: f32 = 48.0;

/// One laid-out operator card in world coordinates (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionedPlanNode {
    /// Plan node id.
    pub id: NodeId,
    /// Left edge of the card in world coordinates.
    pub x: f32,
    /// Top edge of the card in world coordinates.
    pub y: f32,
    /// Depth from the root, with roots at depth 0.
    pub depth: u16,
}

impl PositionedPlanNode {
    /// Center point of the card in world coordinates.
    pub fn center(&self) -> (f32, f32) {
        (self.x + PLAN_CARD_W * 0.5, self.y + PLAN_CARD_H * 0.5)
    }
}

/// One data-flow edge pointing from a child (right) into its parent (left).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanGraphEdge {
    /// Child node at the tail of the arrow, on the right.
    pub from: NodeId,
    /// Parent node at the arrowhead, on the left.
    pub to: NodeId,
    /// Stroke thickness derived from the child's output row count.
    pub thickness: f32,
    /// Heat severity of the child node, when it is hot or carries warnings.
    pub severity: Option<Severity>,
}

/// Complete laid-out plan forest.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanGraphLayout {
    /// Positioned nodes, in plan node order.
    pub nodes: Vec<PositionedPlanNode>,
    /// Data-flow edges from child to parent.
    pub edges: Vec<PlanGraphEdge>,
    /// Content bounds as `(min_x, min_y, max_x, max_y)`, including card dimensions.
    pub bounds: (f32, f32, f32, f32),
}

impl Default for PlanGraphLayout {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            edges: Vec::new(),
            bounds: (0.0, 0.0, 0.0, 0.0),
        }
    }
}

impl PlanGraphLayout {
    /// Looks up the positioned card for `id`.
    pub fn node(&self, id: NodeId) -> Option<&PositionedPlanNode> {
        self.nodes.iter().find(|node| node.id == id)
    }
}

/// Computes a deterministic, non-recursive tree layout for `plan`.
///
/// Roots sit at `x = 0`, children advance one column to the right, leaves occupy successive
/// vertical rows and every parent centers vertically on its positioned children. Multiple roots
/// stack vertically with [`PLAN_ROOT_GAP`] separating their subtrees.
pub fn layout_plan_graph(plan: &ExecutionPlan) -> PlanGraphLayout {
    let mut roots: Vec<NodeId> = plan
        .roots
        .iter()
        .copied()
        .filter(|id| plan.node(*id).is_some())
        .collect();
    if roots.is_empty() {
        roots = plan
            .nodes
            .iter()
            .filter(|node| node.parent.is_none())
            .map(|node| node.id)
            .collect();
    }
    let mut seen_roots = HashSet::new();
    roots.retain(|id| seen_roots.insert(*id));

    let mut positions: HashMap<NodeId, PositionedPlanNode> = HashMap::new();
    let mut visited: HashSet<NodeId> = HashSet::new();
    let mut cursor_y = 0.0_f32;
    let mut placed_any = false;
    let mut stack: Vec<(NodeId, u16, bool)> = Vec::new();

    for root in roots {
        if visited.contains(&root) {
            continue;
        }
        if placed_any {
            cursor_y += PLAN_ROOT_GAP;
        }
        stack.clear();
        stack.push((root, 0, false));
        while let Some((id, depth, expanded)) = stack.pop() {
            if expanded {
                let Some(node) = plan.node(id) else {
                    continue;
                };
                let mut min_child_y = f32::INFINITY;
                let mut max_child_y = f32::NEG_INFINITY;
                let mut child_count = 0usize;
                for child in &node.children {
                    if let Some(position) = positions.get(child) {
                        min_child_y = min_child_y.min(position.y);
                        max_child_y = max_child_y.max(position.y);
                        child_count += 1;
                    }
                }
                let y = if child_count == 0 {
                    let leaf_y = cursor_y;
                    cursor_y += PLAN_CARD_H + PLAN_ROW_GAP;
                    placed_any = true;
                    leaf_y
                } else {
                    (min_child_y + max_child_y) * 0.5
                };
                positions.insert(
                    id,
                    PositionedPlanNode {
                        id,
                        x: f32::from(depth) * (PLAN_CARD_W + PLAN_COL_GAP),
                        y,
                        depth,
                    },
                );
                continue;
            }

            let Some(node) = plan.node(id) else {
                continue;
            };
            if !visited.insert(id) {
                continue;
            }
            stack.push((id, depth, true));
            for child in node.children.iter().rev() {
                if plan.node(*child).is_some() {
                    stack.push((*child, depth.saturating_add(1), false));
                }
            }
        }
    }

    let nodes: Vec<PositionedPlanNode> = plan
        .nodes
        .iter()
        .filter_map(|node| positions.get(&node.id).copied())
        .collect();

    let mut edges = Vec::new();
    let mut seen_edges = HashSet::new();
    for parent in &plan.nodes {
        if !positions.contains_key(&parent.id) {
            continue;
        }
        for child in &parent.children {
            if !positions.contains_key(child) {
                continue;
            }
            let Some(child_node) = plan.node(*child) else {
                continue;
            };
            if !seen_edges.insert((*child, parent.id)) {
                continue;
            }
            edges.push(PlanGraphEdge {
                from: *child,
                to: parent.id,
                thickness: edge_thickness(preferred_rows(child_node)),
                severity: heat_severity(plan, child_node),
            });
        }
    }

    let bounds = if nodes.is_empty() {
        (0.0, 0.0, 0.0, 0.0)
    } else {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for node in &nodes {
            min_x = min_x.min(node.x);
            min_y = min_y.min(node.y);
            max_x = max_x.max(node.x + PLAN_CARD_W);
            max_y = max_y.max(node.y + PLAN_CARD_H);
        }
        (min_x, min_y, max_x, max_y)
    };

    PlanGraphLayout {
        nodes,
        edges,
        bounds,
    }
}

/// Edge stroke thickness for a row count: `(1 + log10(rows + 1)).clamp(1, 6)`.
pub fn edge_thickness(rows: f64) -> f32 {
    let rows = if rows.is_finite() { rows.max(0.0) } else { 0.0 };
    (1.0 + (rows + 1.0).log10()).clamp(1.0, 6.0) as f32
}

fn preferred_rows(node: &PlanNode) -> f64 {
    let value = node
        .rows
        .actual_total
        .filter(|value| value.is_finite())
        .or_else(|| {
            node.rows
                .estimated_total
                .is_finite()
                .then_some(node.rows.estimated_total)
        })
        .unwrap_or(0.0);
    value.max(0.0)
}

fn heat_severity(plan: &ExecutionPlan, node: &PlanNode) -> Option<Severity> {
    let pct_severity = if node.cost.pct.is_finite() && node.cost.pct >= 30.0 {
        Some(Severity::Critical)
    } else if node.cost.pct.is_finite() && node.cost.pct >= 10.0 {
        Some(Severity::Warning)
    } else {
        None
    };
    let warning_severity = node.warnings.iter().map(|warning| warning.severity).max();
    let bottleneck_severity = plan
        .bottlenecks
        .iter()
        .filter(|bottleneck| bottleneck.node_id == node.id)
        .map(|bottleneck| bottleneck.severity)
        .max();
    [pct_severity, warning_severity, bottleneck_severity]
        .into_iter()
        .flatten()
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{
        Dialect, ExplainMode, NodeKind, PlanCost, PlanFormat, PlanRows, PlanWarning, WarningKind,
    };

    fn node(id: u32, operator: &str) -> PlanNode {
        PlanNode {
            id: NodeId(id),
            parent: None,
            children: Vec::new(),
            depth: 0,
            kind: NodeKind::Operator,
            operator: operator.to_string(),
            logical_op: None,
            schema: None,
            relation: None,
            index: None,
            alias: None,
            parallel: false,
            cost: PlanCost::default(),
            rows: PlanRows::default(),
            time: None,
            io: None,
            details: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn connect(nodes: &mut [PlanNode], parent: u32, children: &[u32]) {
        let parent_index = parent as usize;
        let parent_depth = nodes[parent_index].depth;
        nodes[parent_index].children = children.iter().map(|id| NodeId(*id)).collect();
        for child in children {
            let child_index = *child as usize;
            nodes[child_index].parent = Some(NodeId(parent));
            nodes[child_index].depth = parent_depth + 1;
        }
    }

    fn plan_from(nodes: Vec<PlanNode>, roots: &[u32]) -> ExecutionPlan {
        ExecutionPlan {
            mode: ExplainMode::Estimated,
            dialect: Dialect::Postgres,
            nodes,
            roots: roots.iter().map(|id| NodeId(*id)).collect(),
            total_cost: None,
            execution_ms: None,
            planning_ms: None,
            warnings: Vec::new(),
            bottlenecks: Vec::new(),
            missing_indexes: Vec::new(),
            raw_plan: String::new(),
            raw_format: PlanFormat::Json,
            parse_error: None,
        }
    }

    fn assert_no_overlaps(layout: &PlanGraphLayout) {
        for (index, left) in layout.nodes.iter().enumerate() {
            for right in layout.nodes.iter().skip(index + 1) {
                let overlaps_x = left.x < right.x + PLAN_CARD_W && left.x + PLAN_CARD_W > right.x;
                let overlaps_y = left.y < right.y + PLAN_CARD_H && left.y + PLAN_CARD_H > right.y;
                assert!(
                    !(overlaps_x && overlaps_y),
                    "cards {:?} and {:?} overlap: ({}, {}) vs ({}, {})",
                    left.id,
                    right.id,
                    left.x,
                    left.y,
                    right.x,
                    right.y
                );
            }
        }
    }

    #[test]
    fn multi_branch_layout_is_right_to_left_without_overlaps() {
        let mut nodes = vec![
            node(0, "Hash Join"),
            node(1, "Hash"),
            node(2, "Index Scan"),
            node(3, "Seq Scan"),
            node(4, "Index Scan"),
            node(5, "Index Scan"),
        ];
        connect(&mut nodes, 0, &[1, 2]);
        connect(&mut nodes, 1, &[3, 4]);
        connect(&mut nodes, 2, &[5]);
        let layout = layout_plan_graph(&plan_from(nodes, &[0]));
        assert_eq!(layout.nodes.len(), 6);
        assert_eq!(layout.edges.len(), 5);
        assert_no_overlaps(&layout);

        let root = layout.node(NodeId(0)).unwrap();
        assert_eq!(root.x, 0.0);
        assert_eq!(root.depth, 0);
        let pitch = PLAN_CARD_W + PLAN_COL_GAP;
        for id in [1, 2] {
            assert_eq!(layout.node(NodeId(id)).unwrap().x, pitch);
        }
        for id in [3, 4, 5] {
            assert_eq!(layout.node(NodeId(id)).unwrap().x, pitch * 2.0);
        }

        let y3 = layout.node(NodeId(3)).unwrap().y;
        let y4 = layout.node(NodeId(4)).unwrap().y;
        let y5 = layout.node(NodeId(5)).unwrap().y;
        // Successive leaves occupy successive rows, so leaves on the right are below roots.
        let row_pitch = PLAN_CARD_H + PLAN_ROW_GAP;
        assert!(y3.abs() < 1e-4);
        assert!((y4 - y3 - row_pitch).abs() < 1e-4);
        assert!((y5 - y4 - row_pitch).abs() < 1e-4);

        let n1 = layout.node(NodeId(1)).unwrap();
        let n2 = layout.node(NodeId(2)).unwrap();
        assert!((n1.y - (y3 + y4) * 0.5).abs() < 1e-4);
        assert!((n2.y - y5).abs() < 1e-4);
        assert!((root.y - (n1.y + n2.y) * 0.5).abs() < 1e-4);

        for edge in &layout.edges {
            let from = layout.node(edge.from).unwrap();
            let to = layout.node(edge.to).unwrap();
            assert!(
                from.x > to.x,
                "arrow should point left from child to parent: {edge:?}"
            );
        }
    }

    #[test]
    fn multiple_roots_stack_with_extra_gap_and_no_overlaps() {
        let mut nodes = vec![
            node(0, "Root A"),
            node(1, "Root B"),
            node(2, "Leaf A1"),
            node(3, "Leaf A2"),
            node(4, "Leaf B1"),
        ];
        connect(&mut nodes, 0, &[2, 3]);
        connect(&mut nodes, 1, &[4]);
        let layout = layout_plan_graph(&plan_from(nodes, &[0, 1]));
        assert_eq!(layout.nodes.len(), 5);
        assert_no_overlaps(&layout);

        let y2 = layout.node(NodeId(2)).unwrap().y;
        let y3 = layout.node(NodeId(3)).unwrap().y;
        let y4 = layout.node(NodeId(4)).unwrap().y;
        let row_pitch = PLAN_CARD_H + PLAN_ROW_GAP;
        assert!((y3 - y2 - row_pitch).abs() < 1e-4);
        assert!(
            (y4 - y3 - (row_pitch + PLAN_ROOT_GAP)).abs() < 1e-4,
            "second root subtree should start after an extra root gap: y4={y4}, y3={y3}"
        );
        assert_eq!(layout.node(NodeId(0)).unwrap().x, 0.0);
        assert_eq!(layout.node(NodeId(1)).unwrap().x, 0.0);
    }

    #[test]
    fn edge_thickness_scales_with_rows_and_prefers_actual_rows() {
        assert!((edge_thickness(0.0) - 1.0).abs() < 1e-6);
        assert!((edge_thickness(9.0) - 2.0).abs() < 1e-6);
        assert!((edge_thickness(99.0) - 3.0).abs() < 1e-6);
        assert!((edge_thickness(9999.0) - 5.0).abs() < 1e-6);
        assert!((edge_thickness(1e9) - 6.0).abs() < 1e-6);
        assert_eq!(edge_thickness(-50.0), 1.0);
        assert_eq!(edge_thickness(f64::NAN), 1.0);

        let mut parent = node(0, "Root");
        parent.cost.pct = 100.0;
        let mut child = node(1, "Seq Scan");
        child.rows.estimated_total = 9999.0;
        child.rows.actual_total = Some(9.0);
        child.cost.pct = 80.0;
        child.warnings.push(PlanWarning::new(
            WarningKind::Other,
            Severity::Warning,
            "native warning",
        ));
        let mut other = node(2, "Index Scan");
        other.rows.estimated_total = 9999.0;
        let nodes = vec![parent, child, other];
        let mut plan = plan_from(nodes, &[0]);
        plan.nodes[0].children = vec![NodeId(1), NodeId(2)];
        plan.nodes[1].parent = Some(NodeId(0));
        plan.nodes[2].parent = Some(NodeId(0));
        let layout = layout_plan_graph(&plan);
        let actual_edge = layout
            .edges
            .iter()
            .find(|edge| edge.from == NodeId(1))
            .unwrap();
        assert!((actual_edge.thickness - 2.0).abs() < 1e-4);
        assert_eq!(actual_edge.severity, Some(Severity::Critical));
        let estimated_edge = layout
            .edges
            .iter()
            .find(|edge| edge.from == NodeId(2))
            .unwrap();
        assert!((estimated_edge.thickness - 5.0).abs() < 1e-4);
        assert_eq!(estimated_edge.severity, None);
    }

    #[test]
    fn layout_handles_deep_chains_without_recursion() {
        let mut nodes: Vec<PlanNode> = (0..2000).map(|id| node(id, "Operator")).collect();
        for index in 0..1999 {
            nodes[index as usize].children = vec![NodeId(index + 1)];
            nodes[(index + 1) as usize].parent = Some(NodeId(index));
        }
        let layout = layout_plan_graph(&plan_from(nodes, &[0]));
        assert_eq!(layout.nodes.len(), 2000);
        assert_eq!(layout.edges.len(), 1999);
        let last = layout.node(NodeId(1999)).unwrap();
        assert_eq!(last.x, 1999.0 * (PLAN_CARD_W + PLAN_COL_GAP));
        assert_eq!(last.y, 0.0);
        assert_no_overlaps(&layout);
    }
}
