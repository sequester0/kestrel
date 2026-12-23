//! Heuristic execution plan analysis.
//!
//! [`analyze_plan`] is idempotent: it removes previously generated heuristic warnings and
//! recomputes percentages, warnings and bottlenecks while preserving engine-native warnings.

use crate::plan::{
    Bottleneck, ExecutionPlan, NodeId, NodeKind, PlanNode, PlanWarning, Severity, WarningKind,
};

const HEURISTIC_WARNINGS: &[WarningKind] = &[
    WarningKind::RowMisestimate,
    WarningKind::LargeScan,
    WarningKind::KeyLookup,
];

const BLOCKING_OPERATORS: &[&str] = &[
    "Sort",
    "Hash",
    "Aggregate",
    "HashAggregate",
    "GroupAggregate",
    "Materialize",
];

const LARGE_SCAN_OPERATORS: &[&str] = &["Seq Scan", "Table Scan", "Clustered Index Scan"];

/// Computes node percentages, heuristic warnings and ranked bottlenecks for `plan`.
///
/// Calling this function multiple times produces the same result and never removes warnings
/// produced by the database server.
pub fn analyze_plan(plan: &mut ExecutionPlan) {
    plan.warnings
        .retain(|warning| !HEURISTIC_WARNINGS.contains(&warning.kind));
    for node in &mut plan.nodes {
        node.warnings
            .retain(|warning| !HEURISTIC_WARNINGS.contains(&warning.kind));
        node.cost.pct = 0.0;
        if let Some(time) = node.time.as_mut() {
            time.pct = 0.0;
        }
    }

    plan.bottlenecks.clear();

    let has_time = plan
        .nodes
        .iter()
        .any(|node| node.kind == NodeKind::Operator && node.time.is_some());

    let denominator = if has_time {
        plan.nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Operator)
            .filter_map(|node| node.time.as_ref().map(|time| time.exclusive_ms))
            .filter(|value| value.is_finite())
            .sum::<f64>()
    } else {
        plan.nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Operator)
            .filter_map(|node| node.cost.exclusive)
            .filter(|value| value.is_finite())
            .sum::<f64>()
    };

    for node in &mut plan.nodes {
        if node.kind != NodeKind::Operator {
            continue;
        }
        let pct = if denominator > 0.0 && denominator.is_finite() {
            let value = if has_time {
                node.time.as_ref().map_or(0.0, |time| time.exclusive_ms)
            } else {
                node.cost.exclusive.unwrap_or(0.0)
            };
            let pct = if value.is_finite() {
                (value / denominator * 100.0) as f32
            } else {
                0.0
            };
            if pct.is_finite() { pct } else { 0.0 }
        } else {
            0.0
        };
        node.cost.pct = pct;
        if let Some(time) = node.time.as_mut() {
            time.pct = pct;
        }
    }

    for index in 0..plan.nodes.len() {
        let mut warnings = Vec::new();
        collect_heuristic_warnings(plan, index, &mut warnings);
        plan.nodes[index].warnings.extend(warnings);
    }

    let mut candidates: Vec<Bottleneck> = Vec::new();
    for node in &plan.nodes {
        if node.kind != NodeKind::Operator {
            continue;
        }
        let pct = node.cost.pct;
        let critical_warning = node
            .warnings
            .iter()
            .any(|warning| warning.severity == Severity::Critical);
        if pct < 10.0 && !critical_warning {
            continue;
        }

        let severity = node
            .warnings
            .iter()
            .map(|warning| warning.severity)
            .max()
            .unwrap_or(Severity::Info);
        let title = match &node.relation {
            Some(relation) if !relation.is_empty() => {
                format!("{} on {}", node.operator, relation)
            }
            _ => node.operator.clone(),
        };
        let reason = node
            .warnings
            .iter()
            .find(|warning| warning.severity == severity)
            .map(|warning| warning.message.clone())
            .unwrap_or_else(|| {
                if has_time {
                    format!("{pct:.1}% of execution time")
                } else {
                    format!("{pct:.1}% of estimated cost")
                }
            });
        candidates.push(Bottleneck {
            node_id: node.id,
            title,
            reason,
            pct,
            severity,
        });
    }

    candidates.sort_by(|left, right| {
        right
            .severity
            .cmp(&left.severity)
            .then_with(|| right.pct.total_cmp(&left.pct))
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    candidates.truncate(5);
    plan.bottlenecks = candidates;
}

fn collect_heuristic_warnings(plan: &ExecutionPlan, index: usize, warnings: &mut Vec<PlanWarning>) {
    let node = &plan.nodes[index];
    if node.kind != NodeKind::Operator {
        return;
    }
    let pct = node.cost.pct;

    collect_row_misestimate(plan, node, warnings);
    collect_large_scan(node, pct, warnings);
    collect_key_lookup(node, pct, warnings);
}

fn collect_row_misestimate(plan: &ExecutionPlan, node: &PlanNode, warnings: &mut Vec<PlanWarning>) {
    if node.rows.loops == Some(0.0) {
        return;
    }
    let Some(actual) = node.rows.actual_total else {
        return;
    };
    let estimated = node.rows.estimated_total;
    if !estimated.is_finite() || !actual.is_finite() {
        return;
    }

    let estimated_side = estimated.max(1.0);
    let actual_side = actual.max(1.0);
    if estimated_side <= 0.0 || actual_side <= 0.0 {
        return;
    }
    let ratio = estimated_side / actual_side;
    let ratio = ratio.max(1.0 / ratio);
    if !ratio.is_finite() {
        return;
    }
    let magnitude = estimated.max(actual);

    if estimated > actual && overestimate_explained_by_limit(plan, node.id) {
        return;
    }

    let severity = if ratio >= 100.0 && magnitude >= 10_000.0 {
        Some(Severity::Critical)
    } else if ratio >= 10.0 && magnitude >= 1_000.0 {
        Some(Severity::Warning)
    } else {
        None
    };
    let Some(severity) = severity else {
        return;
    };

    warnings.push(PlanWarning::new(
        WarningKind::RowMisestimate,
        severity,
        format!(
            "Estimated {:.0} rows but actual {:.0} rows ({ratio:.1}x misestimate)",
            estimated, actual
        ),
    ));
}

fn overestimate_explained_by_limit(plan: &ExecutionPlan, node_id: NodeId) -> bool {
    let mut parent = plan.nodes[node_id.0 as usize].parent;
    while let Some(parent_id) = parent {
        let Some(ancestor) = plan.nodes.get(parent_id.0 as usize) else {
            break;
        };
        if ancestor.kind == NodeKind::Operator {
            let operator = normalized_operator(&ancestor.operator);
            if operator == "Limit" || operator == "Top" {
                return true;
            }
            if BLOCKING_OPERATORS.contains(&operator) {
                return false;
            }
        }
        parent = ancestor.parent;
    }
    false
}

fn collect_large_scan(node: &PlanNode, pct: f32, warnings: &mut Vec<PlanWarning>) {
    let operator = normalized_operator(&node.operator);
    if !LARGE_SCAN_OPERATORS.contains(&operator) {
        return;
    }
    let fallback = node.rows.actual_total.unwrap_or(node.rows.estimated_total);
    let scanned = node.rows.scanned.unwrap_or(fallback);
    if !scanned.is_finite() || scanned < 10_000.0 {
        return;
    }
    let loops = node.rows.loops.unwrap_or(1.0);
    let filtered_fraction = if let Some(removed) = node.rows.removed_by_filter {
        if scanned > 0.0 {
            removed * loops / scanned
        } else {
            0.0
        }
    } else if scanned > 0.0 {
        // SQL Server reports rows read separately from rows returned, so input rows are the
        // scanned count and the output is the rows the operator produced.
        let output = node.rows.actual_total.unwrap_or(node.rows.estimated_total);
        (scanned - output).max(0.0) / scanned
    } else {
        0.0
    };
    if filtered_fraction >= 0.90 || pct >= 25.0 {
        warnings.push(PlanWarning::new(
            WarningKind::LargeScan,
            Severity::Warning,
            format!(
                "Large {} scanning {:.0} rows ({:.1}% filtered out, {:.1}% of plan)",
                node.operator,
                scanned,
                (filtered_fraction * 100.0).clamp(0.0, 100.0),
                pct
            ),
        ));
    }
}

fn collect_key_lookup(node: &PlanNode, pct: f32, warnings: &mut Vec<PlanWarning>) {
    if node.operator != "Key Lookup" && node.operator != "RID Lookup" {
        return;
    }
    let loops = node.rows.loops.unwrap_or(1.0);
    if loops >= 100.0 || pct >= 10.0 {
        warnings.push(PlanWarning::new(
            WarningKind::KeyLookup,
            Severity::Warning,
            format!(
                "{} executed {} time(s) ({:.1}% of plan)",
                node.operator,
                format_number(loops),
                pct
            ),
        ));
    }
}

fn normalized_operator(operator: &str) -> &str {
    operator.strip_prefix("Parallel ").unwrap_or(operator)
}

fn format_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{
        ExecutionPlan, ExplainMode, NodeId, NodeKind, PlanCost, PlanNode, PlanRows, PlanTime,
        PlanWarning, WarningKind,
    };
    use crate::sql_guard::Dialect;

    fn node(id: u32, operator: &str, cost: Option<f64>, time: Option<(f64, f64)>) -> PlanNode {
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
            cost: PlanCost {
                startup: None,
                total: cost,
                exclusive: cost,
                pct: 0.0,
            },
            rows: PlanRows::default(),
            time: time.map(|(total, exclusive)| PlanTime {
                total_ms: total,
                exclusive_ms: exclusive,
                pct: 0.0,
            }),
            io: None,
            details: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn plan_with(nodes: Vec<PlanNode>) -> ExecutionPlan {
        let roots = nodes
            .iter()
            .filter(|node| node.parent.is_none())
            .map(|node| node.id)
            .collect();
        ExecutionPlan {
            mode: if nodes.iter().any(|node| node.time.is_some()) {
                ExplainMode::Actual
            } else {
                ExplainMode::Estimated
            },
            dialect: Dialect::Postgres,
            nodes,
            roots,
            total_cost: None,
            execution_ms: None,
            planning_ms: None,
            warnings: Vec::new(),
            bottlenecks: Vec::new(),
            missing_indexes: Vec::new(),
            raw_plan: String::new(),
            raw_format: crate::plan::PlanFormat::Json,
            parse_error: None,
        }
    }

    #[test]
    fn percentages_use_time_when_available_and_sum_to_100() {
        let mut plan = plan_with(vec![
            node(0, "Seq Scan", Some(100.0), Some((10.0, 7.0))),
            node(1, "Sort", Some(50.0), Some((5.0, 3.0))),
        ]);
        analyze_plan(&mut plan);
        assert!((plan.nodes[0].cost.pct - 70.0).abs() < 0.01);
        assert!((plan.nodes[0].time.as_ref().unwrap().pct - 70.0).abs() < 0.01);
        assert!((plan.nodes[1].cost.pct - 30.0).abs() < 0.01);
        let sum: f32 = plan.nodes.iter().map(|node| node.cost.pct).sum();
        assert!((sum - 100.0).abs() < 0.01);
    }

    #[test]
    fn percentages_use_cost_when_estimated_and_zero_cost_is_zero_not_nan() {
        let mut plan = plan_with(vec![
            node(0, "Seq Scan", Some(75.0), None),
            node(1, "Sort", Some(25.0), None),
        ]);
        analyze_plan(&mut plan);
        assert_eq!(plan.nodes[0].cost.pct, 75.0);
        assert_eq!(plan.nodes[1].cost.pct, 25.0);

        let mut zero = plan_with(vec![
            node(0, "Seq Scan", Some(0.0), None),
            node(1, "Sort", None, None),
        ]);
        analyze_plan(&mut zero);
        for node in &zero.nodes {
            assert_eq!(node.cost.pct, 0.0);
            assert!(node.cost.pct.is_finite());
        }
    }

    #[test]
    fn analysis_is_idempotent_and_preserves_native_warnings() {
        let mut plan = plan_with(vec![PlanNode {
            rows: PlanRows {
                estimated: 100_000.0,
                estimated_total: 100_000.0,
                actual_total: Some(100.0),
                loops: Some(1.0),
                scanned: Some(100_000.0),
                removed_by_filter: Some(99_900.0),
            },
            warnings: vec![PlanWarning::new(
                WarningKind::Spill,
                Severity::Warning,
                "native spill",
            )],
            ..node(0, "Seq Scan", Some(100.0), None)
        }]);
        analyze_plan(&mut plan);
        let first = plan.clone();
        analyze_plan(&mut plan);
        assert_eq!(plan, first);
        assert!(
            plan.nodes[0]
                .warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::Spill)
        );
        assert!(
            plan.nodes[0]
                .warnings
                .iter()
                .filter(|warning| warning.kind == WarningKind::RowMisestimate)
                .count()
                == 1
        );
        assert!(
            plan.nodes[0]
                .warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::LargeScan)
        );
    }

    #[test]
    fn row_misestimate_thresholds_and_limit_suppression() {
        let mut plan = plan_with(vec![
            PlanNode {
                rows: PlanRows {
                    estimated: 100_000.0,
                    estimated_total: 100_000.0,
                    actual_total: Some(100.0),
                    loops: Some(1.0),
                    ..PlanRows::default()
                },
                ..node(0, "Seq Scan", Some(50.0), None)
            },
            PlanNode {
                rows: PlanRows {
                    estimated: 5_000.0,
                    estimated_total: 5_000.0,
                    actual_total: Some(500.0),
                    loops: Some(1.0),
                    ..PlanRows::default()
                },
                ..node(1, "Index Scan", Some(50.0), None)
            },
            PlanNode {
                rows: PlanRows {
                    estimated: 90.0,
                    estimated_total: 90.0,
                    actual_total: Some(10.0),
                    loops: Some(1.0),
                    ..PlanRows::default()
                },
                ..node(2, "Index Scan", Some(0.0), None)
            },
        ]);
        plan.nodes[0].parent = Some(NodeId(2));
        plan.nodes[0].depth = 1;
        plan.nodes[2].children = vec![NodeId(0)];
        plan.nodes[2].operator = "Limit".to_string();
        analyze_plan(&mut plan);
        assert!(
            plan.nodes[0]
                .warnings
                .iter()
                .all(|warning| warning.kind != WarningKind::RowMisestimate),
            "overestimate under Limit should be suppressed"
        );
        assert!(plan.nodes[1].warnings.iter().any(|warning| {
            warning.kind == WarningKind::RowMisestimate && warning.severity == Severity::Warning
        }));
        assert!(
            plan.nodes[2]
                .warnings
                .iter()
                .all(|warning| { warning.kind != WarningKind::RowMisestimate })
        );

        let mut critical = plan_with(vec![PlanNode {
            rows: PlanRows {
                estimated: 10_000.0,
                estimated_total: 10_000.0,
                actual_total: Some(10.0),
                loops: Some(1.0),
                ..PlanRows::default()
            },
            ..node(0, "Index Scan", Some(100.0), None)
        }]);
        analyze_plan(&mut critical);
        assert!(critical.nodes[0].warnings.iter().any(|warning| {
            warning.kind == WarningKind::RowMisestimate && warning.severity == Severity::Critical
        }));
    }

    #[test]
    fn blocking_operator_stops_limit_suppression() {
        let mut plan = plan_with(vec![
            PlanNode {
                rows: PlanRows {
                    estimated: 100_000.0,
                    estimated_total: 100_000.0,
                    actual_total: Some(100.0),
                    loops: Some(1.0),
                    ..PlanRows::default()
                },
                ..node(0, "Seq Scan", Some(1.0), None)
            },
            node(1, "Sort", Some(1.0), None),
            node(2, "Limit", Some(1.0), None),
        ]);
        plan.nodes[0].parent = Some(NodeId(1));
        plan.nodes[1].parent = Some(NodeId(2));
        plan.nodes[1].children = vec![NodeId(0)];
        plan.nodes[2].children = vec![NodeId(1)];
        analyze_plan(&mut plan);
        assert!(plan.nodes[0].warnings.iter().any(|warning| {
            warning.kind == WarningKind::RowMisestimate && warning.severity == Severity::Critical
        }));
    }

    #[test]
    fn selective_mssql_scan_without_removed_by_filter_uses_scanned_rows() {
        let mut plan = plan_with(vec![
            PlanNode {
                rows: PlanRows {
                    estimated: 5.0,
                    estimated_total: 5.0,
                    actual_total: Some(5.0),
                    loops: Some(1.0),
                    scanned: Some(100_000.0),
                    removed_by_filter: None,
                },
                ..node(0, "Table Scan", Some(1.0), None)
            },
            node(1, "Sort", Some(99.0), None),
        ]);
        analyze_plan(&mut plan);
        assert!(plan.nodes[0].cost.pct < 25.0);
        let warning = plan.nodes[0]
            .warnings
            .iter()
            .find(|warning| warning.kind == WarningKind::LargeScan)
            .expect("selective scan should raise LargeScan");
        assert!(
            warning.message.contains("100000 rows"),
            "{}",
            warning.message
        );
        assert!(
            warning.message.contains("filtered out"),
            "{}",
            warning.message
        );
    }

    #[test]
    fn large_scan_key_lookup_and_max_five_bottlenecks() {
        let mut nodes = vec![
            PlanNode {
                rows: PlanRows {
                    estimated: 20_000.0,
                    estimated_total: 20_000.0,
                    actual_total: Some(20_000.0),
                    loops: Some(1.0),
                    scanned: Some(20_000.0),
                    removed_by_filter: Some(18_000.0),
                },
                ..node(0, "Seq Scan", Some(100.0), None)
            },
            PlanNode {
                rows: PlanRows {
                    actual_total: Some(500.0),
                    loops: Some(500.0),
                    ..PlanRows::default()
                },
                ..node(1, "Key Lookup", Some(100.0), None)
            },
        ];
        for index in 0..6 {
            nodes.push(node(index + 2, "Filter", Some(50.0), None));
        }
        let mut plan = plan_with(nodes);
        analyze_plan(&mut plan);
        assert!(
            plan.nodes[0]
                .warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::LargeScan)
        );
        assert!(
            plan.nodes[1]
                .warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::KeyLookup)
        );
        assert_eq!(plan.bottlenecks.len(), 5);
        assert!(
            plan.bottlenecks
                .windows(2)
                .all(|pair| pair[0].severity >= pair[1].severity && pair[0].pct >= pair[1].pct)
        );
    }
}
