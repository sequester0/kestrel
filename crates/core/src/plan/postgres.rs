//! PostgreSQL `EXPLAIN (FORMAT JSON)` parser.

use std::collections::HashMap;

use serde_json::Value;

use crate::error::{CoreError, CoreResult};
use crate::plan::{
    DetailKind, ExecutionPlan, ExplainMode, NodeId, NodeKind, PlanCost, PlanDetail, PlanFormat,
    PlanIo, PlanNode, PlanRows, PlanTime, PlanWarning, Severity, WarningKind, analyze_plan,
};
use crate::sql_guard::Dialect;

/// Parses PostgreSQL `EXPLAIN (FORMAT JSON)` output, estimated or actual.
pub fn parse_postgres_plan(json: &str) -> CoreResult<ExecutionPlan> {
    let root_value: Value = serde_json::from_str(json)?;
    let root = match &root_value {
        Value::Array(items) => items
            .first()
            .ok_or_else(|| CoreError::Query("PostgreSQL plan JSON array is empty".to_string()))?,
        Value::Object(_) => &root_value,
        _ => {
            return Err(CoreError::Query(
                "PostgreSQL plan JSON must be an object or array".to_string(),
            ));
        }
    };

    let plan_value = root.get("Plan").ok_or_else(|| {
        CoreError::Query("PostgreSQL plan JSON has no \"Plan\" object".to_string())
    })?;
    if !plan_value.is_object() {
        return Err(CoreError::Query(
            "PostgreSQL plan \"Plan\" entry is not an object".to_string(),
        ));
    }

    let mode = if plan_value.get("Actual Loops").is_some() {
        ExplainMode::Actual
    } else {
        ExplainMode::Estimated
    };

    let mut state = PgState::default();
    let root_id = parse_node(&mut state, plan_value, None, 0, 1.0)?;
    finalize_exclusive_metrics(&mut state);

    let mut plan = ExecutionPlan {
        mode,
        dialect: Dialect::Postgres,
        total_cost: state.nodes[root_id.0 as usize].cost.total,
        nodes: state.nodes,
        roots: vec![root_id],
        execution_ms: root.get("Execution Time").and_then(Value::as_f64),
        planning_ms: root.get("Planning Time").and_then(Value::as_f64),
        warnings: Vec::new(),
        bottlenecks: Vec::new(),
        missing_indexes: Vec::new(),
        raw_plan: json.to_string(),
        raw_format: PlanFormat::Json,
        parse_error: None,
    };

    if root.get("JIT").is_some_and(|value| !value.is_null()) {
        plan.warnings.push(PlanWarning::new(
            WarningKind::Jit,
            Severity::Info,
            "JIT compilation was used",
        ));
    }
    if let Some(triggers) = root.get("Triggers").filter(|value| !value.is_null()) {
        let empty = triggers.as_array().is_some_and(|items| items.is_empty());
        if !empty {
            let names: Vec<String> = triggers
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|trigger| {
                    trigger
                        .get("Trigger Name")
                        .and_then(Value::as_str)
                        .or_else(|| trigger.get("Name").and_then(Value::as_str))
                        .map(str::to_string)
                        .or_else(|| trigger.as_str().map(str::to_string))
                })
                .collect();
            let message = if names.is_empty() {
                "Triggers fired during execution".to_string()
            } else {
                format!("Triggers fired: {}", names.join(", "))
            };
            plan.warnings.push(PlanWarning::new(
                WarningKind::Triggers,
                Severity::Warning,
                message,
            ));
        }
    }

    analyze_plan(&mut plan);
    Ok(plan)
}

#[derive(Default)]
struct PgState {
    nodes: Vec<PlanNode>,
    inclusive_time: Vec<Option<f64>>,
    inclusive_cost: Vec<Option<f64>>,
    inclusive_io: Vec<Option<PlanIo>>,
    /// CTE name for a node that is a `Parent Relationship: InitPlan` child defining a CTE.
    cte_def: Vec<Option<String>>,
    /// CTE name for a `CTE Scan` node.
    cte_scan: Vec<Option<String>>,
    spill_reasons: Vec<Vec<String>>,
}

fn parse_node(
    state: &mut PgState,
    obj: &Value,
    parent: Option<NodeId>,
    depth: u16,
    divisor: f64,
) -> CoreResult<NodeId> {
    if !obj.is_object() {
        return Err(CoreError::Query(
            "PostgreSQL plan node is not an object".to_string(),
        ));
    }

    let node_type = str_field(obj, "Node Type").unwrap_or("Unknown");
    let parallel = bool_field(obj, "Parallel Aware").unwrap_or(false);

    let mut operator = node_type.to_string();
    if node_type == "Aggregate"
        && let Some(strategy) = str_field(obj, "Strategy")
    {
        let lower = strategy.to_ascii_lowercase();
        operator = match lower.as_str() {
            "hashed" | "hash" => "HashAggregate".to_string(),
            "sorted" | "sort" => "GroupAggregate".to_string(),
            "mixed" => "MixedAggregate".to_string(),
            other if other.contains("hash") => "HashAggregate".to_string(),
            other if other.contains("sort") || other.contains("group") => {
                "GroupAggregate".to_string()
            }
            _ => operator,
        };
    } else if node_type == "ModifyTable"
        && let Some(operation) = str_field(obj, "Operation")
        && !operation.is_empty()
    {
        operator = format!("{node_type} ({operation})");
    }
    if parallel && !operator.starts_with("Parallel ") {
        operator = format!("Parallel {operator}");
    }

    let cost_total = f64_field(obj, "Total Cost");
    let cost = PlanCost {
        startup: f64_field(obj, "Startup Cost"),
        total: cost_total,
        exclusive: None,
        pct: 0.0,
    };

    let estimated = f64_field(obj, "Plan Rows").unwrap_or(0.0);
    let loops = f64_field(obj, "Actual Loops");
    let estimated_total = if loops == Some(0.0) {
        estimated
    } else {
        estimated * loops.unwrap_or(1.0)
    };
    let actual_total = f64_field(obj, "Actual Rows").map(|rows| rows * loops.unwrap_or(1.0));
    let removed_values: Vec<f64> = [
        "Rows Removed by Filter",
        "Rows Removed by Index Recheck",
        "Rows Removed by Join Filter",
    ]
    .into_iter()
    .filter_map(|key| f64_field(obj, key))
    .collect();
    let removed_by_filter = if removed_values.is_empty() {
        None
    } else {
        Some(removed_values.iter().sum())
    };
    let scanned = actual_total.and_then(|actual| {
        removed_by_filter.map(|removed| actual + removed * loops.unwrap_or(1.0))
    });
    let rows = PlanRows {
        estimated,
        estimated_total,
        actual_total,
        loops,
        scanned,
        removed_by_filter,
    };

    let inclusive_time = f64_field(obj, "Actual Total Time")
        .map(|total_time| total_time * loops.unwrap_or(1.0) / divisor);
    let time = inclusive_time.map(|ms| PlanTime {
        total_ms: ms,
        exclusive_ms: 0.0,
        pct: 0.0,
    });

    let inclusive_io = read_io(obj);

    let cte_def = if str_field(obj, "Parent Relationship") == Some("InitPlan") {
        str_field(obj, "Subplan Name")
            .and_then(|name| name.strip_prefix("CTE "))
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    let cte_scan = str_field(obj, "CTE Name")
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);

    let mut spill_reasons = Vec::new();
    if str_field(obj, "Sort Space Type").is_some_and(|kind| kind.eq_ignore_ascii_case("Disk")) {
        spill_reasons.push("Sort spilled to disk".to_string());
    }
    if f64_field(obj, "Hash Batches").is_some_and(|batches| batches > 1.0) {
        let batches = f64_field(obj, "Hash Batches").unwrap_or_default();
        spill_reasons.push(format!("Hash used {} batches", format_number(batches)));
    }
    if f64_field(obj, "HashAgg Batches").is_some_and(|batches| batches > 1.0) {
        let batches = f64_field(obj, "HashAgg Batches").unwrap_or_default();
        spill_reasons.push(format!(
            "HashAggregate used {} batches",
            format_number(batches)
        ));
    }

    let node = PlanNode {
        id: NodeId(state.nodes.len() as u32),
        parent,
        children: Vec::new(),
        depth,
        kind: NodeKind::Operator,
        operator,
        logical_op: None,
        schema: str_field(obj, "Schema").map(str::to_string),
        relation: str_field(obj, "Relation Name").map(str::to_string),
        index: str_field(obj, "Index Name").map(str::to_string),
        alias: str_field(obj, "Alias").map(str::to_string),
        parallel,
        cost,
        rows,
        time,
        io: None,
        details: read_details(obj),
        warnings: Vec::new(),
    };

    let id = node.id;
    let index = id.0 as usize;
    state.nodes.push(node);
    state.inclusive_time.push(inclusive_time);
    state.inclusive_cost.push(cost_total);
    state.inclusive_io.push(inclusive_io);
    state.cte_def.push(cte_def);
    state.cte_scan.push(cte_scan);
    state.spill_reasons.push(spill_reasons);

    let child_divisor = match node_type {
        "Gather" | "Gather Merge" => {
            let workers = f64_field(obj, "Workers Launched").unwrap_or(0.0).max(0.0);
            (workers + 1.0).max(1.0)
        }
        _ => divisor,
    };

    if let Some(plans) = obj.get("Plans").and_then(Value::as_array) {
        for child in plans {
            let child_id = parse_node(
                state,
                child,
                Some(id),
                depth.saturating_add(1),
                child_divisor,
            )?;
            state.nodes[index].children.push(child_id);
        }
    }

    Ok(id)
}

fn finalize_exclusive_metrics(state: &mut PgState) {
    let count = state.nodes.len();

    let mut exclusive_time: Vec<Option<f64>> = vec![None; count];
    let mut exclusive_cost: Vec<Option<f64>> = vec![None; count];
    let mut exclusive_io: Vec<Option<PlanIo>> = vec![None; count];

    for index in 0..count {
        let children = &state.nodes[index].children;
        let mut child_time = 0.0;
        let mut child_cost = 0.0;
        let mut child_io = IoSum::default();
        for child in children {
            let child_index = child.0 as usize;
            if let Some(value) = state.inclusive_cost[child_index] {
                child_cost += value;
            }
            if state.cte_def[child_index].is_some() {
                continue;
            }
            if let Some(value) = state.inclusive_time[child_index] {
                child_time += value;
            }
            if let Some(io) = &state.inclusive_io[child_index] {
                child_io.add(io);
            }
        }
        if let Some(inclusive) = state.inclusive_time[index] {
            exclusive_time[index] = Some((inclusive - child_time).max(0.0));
        }
        if let Some(inclusive) = state.inclusive_cost[index] {
            exclusive_cost[index] = Some((inclusive - child_cost).max(0.0));
        }
        if let Some(inclusive) = &state.inclusive_io[index] {
            exclusive_io[index] = Some(PlanIo {
                hit: inclusive
                    .hit
                    .map(|value| value.saturating_sub(child_io.hit)),
                read: inclusive
                    .read
                    .map(|value| value.saturating_sub(child_io.read)),
                dirtied: inclusive
                    .dirtied
                    .map(|value| value.saturating_sub(child_io.dirtied)),
                written: inclusive
                    .written
                    .map(|value| value.saturating_sub(child_io.written)),
                temp_read: inclusive
                    .temp_read
                    .map(|value| value.saturating_sub(child_io.temp_read)),
                temp_written: inclusive
                    .temp_written
                    .map(|value| value.saturating_sub(child_io.temp_written)),
            });
        }
    }

    // CTE definitions are attached as InitPlan children. Cost is always attributed by subtracting
    // every direct child's inclusive cost from its parent, so CTE InitPlan cost stays on that
    // parent's exclusive cost. Time and I/O belong to the matching CTE Scan nodes instead, so
    // subtract each definition's inclusive time/I/O from matching CTE Scans proportionally to
    // each scan's inclusive metric.
    let mut cte_defs: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, name) in state.cte_def.iter().enumerate() {
        if let Some(name) = name {
            cte_defs.entry(name.clone()).or_default().push(index);
        }
    }
    let mut cte_scans: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, name) in state.cte_scan.iter().enumerate() {
        if let Some(name) = name {
            cte_scans.entry(name.clone()).or_default().push(index);
        }
    }

    for (name, defs) in &cte_defs {
        let Some(scans) = cte_scans.get(name) else {
            continue;
        };

        allocate_f64_metric(&mut exclusive_time, &state.inclusive_time, scans, defs);

        allocate_io_metric(
            &mut exclusive_io,
            &state.inclusive_io,
            scans,
            defs,
            |io| io.hit,
            |io, value| io.hit = value,
        );
        allocate_io_metric(
            &mut exclusive_io,
            &state.inclusive_io,
            scans,
            defs,
            |io| io.read,
            |io, value| io.read = value,
        );
        allocate_io_metric(
            &mut exclusive_io,
            &state.inclusive_io,
            scans,
            defs,
            |io| io.dirtied,
            |io, value| io.dirtied = value,
        );
        allocate_io_metric(
            &mut exclusive_io,
            &state.inclusive_io,
            scans,
            defs,
            |io| io.written,
            |io, value| io.written = value,
        );
        allocate_io_metric(
            &mut exclusive_io,
            &state.inclusive_io,
            scans,
            defs,
            |io| io.temp_read,
            |io, value| io.temp_read = value,
        );
        allocate_io_metric(
            &mut exclusive_io,
            &state.inclusive_io,
            scans,
            defs,
            |io| io.temp_written,
            |io, value| io.temp_written = value,
        );
    }

    for index in 0..count {
        state.nodes[index].cost.exclusive = exclusive_cost[index];
        if let Some(time) = state.nodes[index].time.as_mut() {
            time.exclusive_ms = exclusive_time[index].unwrap_or(0.0);
        }
        state.nodes[index].io = exclusive_io[index].clone();

        if let Some(written) = exclusive_io[index].as_ref().and_then(|io| io.temp_written)
            && written > 0
        {
            state.spill_reasons[index].push(format!("Wrote {written} temp block(s) to disk"));
        }
        if state.spill_reasons[index].is_empty() {
            continue;
        }
        let reasons = std::mem::take(&mut state.spill_reasons[index]);
        state.nodes[index].warnings.push(PlanWarning::new(
            WarningKind::Spill,
            Severity::Warning,
            reasons.join("; "),
        ));
    }
}

fn allocate_f64_metric(
    exclusive: &mut [Option<f64>],
    inclusive: &[Option<f64>],
    scans: &[usize],
    defs: &[usize],
) {
    if !defs.iter().any(|&index| inclusive[index].is_some()) {
        return;
    }
    let def_sum: f64 = defs.iter().filter_map(|&index| inclusive[index]).sum();
    if def_sum <= 0.0 {
        return;
    }
    let scan_total: f64 = scans
        .iter()
        .filter_map(|&index| inclusive[index])
        .filter(|value| value.is_finite() && *value > 0.0)
        .sum();
    if scan_total > 0.0 {
        for &scan in scans {
            let Some(scan_value) = inclusive[scan] else {
                continue;
            };
            if !scan_value.is_finite() || scan_value <= 0.0 {
                continue;
            }
            let share = def_sum * (scan_value / scan_total);
            if let Some(value) = exclusive[scan].as_mut() {
                *value = (*value - share).max(0.0);
            }
        }
    } else {
        let candidates: Vec<usize> = scans
            .iter()
            .copied()
            .filter(|&index| inclusive[index].is_some())
            .collect();
        if candidates.is_empty() {
            return;
        }
        let share = def_sum / candidates.len() as f64;
        for scan in candidates {
            if let Some(value) = exclusive[scan].as_mut() {
                *value = (*value - share).max(0.0);
            }
        }
    }
}

fn allocate_io_metric<F, S>(
    exclusive: &mut [Option<PlanIo>],
    inclusive: &[Option<PlanIo>],
    scans: &[usize],
    defs: &[usize],
    get: F,
    set: S,
) where
    F: Fn(&PlanIo) -> Option<u64>,
    S: Fn(&mut PlanIo, Option<u64>),
{
    let def_sum: u64 = defs
        .iter()
        .filter_map(|&index| inclusive[index].as_ref().and_then(&get))
        .sum();
    if def_sum == 0 {
        return;
    }
    let scan_total: u64 = scans
        .iter()
        .filter_map(|&index| inclusive[index].as_ref().and_then(&get))
        .sum();
    if scan_total == 0 {
        return;
    }
    for &scan in scans {
        let Some(scan_value) = inclusive[scan].as_ref().and_then(&get) else {
            continue;
        };
        let share = ((def_sum as f64) * (scan_value as f64) / (scan_total as f64)).round() as u64;
        if let Some(io) = exclusive[scan].as_mut() {
            let current = get(io).unwrap_or(0);
            set(io, Some(current.saturating_sub(share)));
        }
    }
}

#[derive(Default)]
struct IoSum {
    hit: u64,
    read: u64,
    dirtied: u64,
    written: u64,
    temp_read: u64,
    temp_written: u64,
}

impl IoSum {
    fn add(&mut self, io: &PlanIo) {
        self.hit += io.hit.unwrap_or(0);
        self.read += io.read.unwrap_or(0);
        self.dirtied += io.dirtied.unwrap_or(0);
        self.written += io.written.unwrap_or(0);
        self.temp_read += io.temp_read.unwrap_or(0);
        self.temp_written += io.temp_written.unwrap_or(0);
    }
}

fn read_io(obj: &Value) -> Option<PlanIo> {
    let sum_blocks = |keys: &[&str]| -> Option<u64> {
        let values: Vec<u64> = keys
            .iter()
            .filter_map(|key| obj.get(*key).and_then(value_to_u64))
            .collect();
        if values.is_empty() {
            None
        } else {
            Some(values.into_iter().sum())
        }
    };

    let hit = sum_blocks(&["Shared Hit Blocks", "Local Hit Blocks"]);
    let read = sum_blocks(&["Shared Read Blocks", "Local Read Blocks"]);
    let dirtied = sum_blocks(&["Shared Dirtied Blocks", "Local Dirtied Blocks"]);
    let written = sum_blocks(&["Shared Written Blocks", "Local Written Blocks"]);
    let temp_read = obj.get("Temp Read Blocks").and_then(value_to_u64);
    let temp_written = obj.get("Temp Written Blocks").and_then(value_to_u64);

    if hit.is_none()
        && read.is_none()
        && dirtied.is_none()
        && written.is_none()
        && temp_read.is_none()
        && temp_written.is_none()
    {
        None
    } else {
        Some(PlanIo {
            hit,
            read,
            dirtied,
            written,
            temp_read,
            temp_written,
        })
    }
}

fn read_details(obj: &Value) -> Vec<PlanDetail> {
    const FIELDS: &[(&str, DetailKind)] = &[
        ("Output", DetailKind::Output),
        ("Filter", DetailKind::Filter),
        ("Index Cond", DetailKind::IndexCond),
        ("Recheck Cond", DetailKind::IndexCond),
        ("Hash Cond", DetailKind::JoinCond),
        ("Merge Cond", DetailKind::JoinCond),
        ("Join Cond", DetailKind::JoinCond),
        ("Join Filter", DetailKind::JoinCond),
        ("Sort Key", DetailKind::SortKey),
        ("Group Key", DetailKind::GroupKey),
    ];

    let mut details = Vec::new();
    for (key, kind) in FIELDS {
        if let Some(value) = obj.get(*key).filter(|value| !value.is_null()) {
            let text = display_value(value);
            if !text.is_empty() {
                details.push(PlanDetail::new(*kind, *key, text));
            }
        }
    }
    details
}

fn display_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(display_value)
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Object(_) => value.to_string(),
    }
}

fn str_field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn f64_field(obj: &Value, key: &str) -> Option<f64> {
    match obj.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn bool_field(obj: &Value, key: &str) -> Option<bool> {
    match obj.get(key)? {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        Value::Number(number) => number.as_f64().map(|value| value != 0.0),
        _ => None,
    }
}

fn value_to_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|v| *v >= 0.0)
                .map(|v| v.round() as u64)
        }),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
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
    use crate::plan::{ExecutionPlan, NodeKind};

    fn node_by_operator<'a>(plan: &'a ExecutionPlan, operator: &str) -> &'a PlanNode {
        plan.nodes
            .iter()
            .find(|node| node.operator == operator)
            .unwrap_or_else(|| panic!("missing operator {operator} in {plan:#?}"))
    }

    #[test]
    fn parses_estimated_plan_and_names_aggregate_and_parallel_scan() {
        let json = r#"[
          {
            "Plan": {
              "Node Type": "Aggregate",
              "Strategy": "Hashed",
              "Parallel Aware": true,
              "Startup Cost": 10.0,
              "Total Cost": 50.0,
              "Plan Rows": 12,
              "Plans": [
                {
                  "Node Type": "Seq Scan",
                  "Parallel Aware": true,
                  "Relation Name": "users",
                  "Schema": "public",
                  "Alias": "u",
                  "Startup Cost": 0.0,
                  "Total Cost": 40.0,
                  "Plan Rows": 100,
                  "Filter": "(id > 5)",
                  "Output": ["id", "name"],
                  "Parent Relationship": "Outer"
                }
              ]
            },
            "Planning Time": 1.25
          }
        ]"#;
        let plan = parse_postgres_plan(json).unwrap();
        assert_eq!(plan.mode, ExplainMode::Estimated);
        assert_eq!(plan.dialect, Dialect::Postgres);
        assert_eq!(plan.planning_ms, Some(1.25));
        assert_eq!(plan.total_cost, Some(50.0));
        assert_eq!(plan.nodes[0].operator, "Parallel HashAggregate");
        assert_eq!(plan.nodes[1].operator, "Parallel Seq Scan");
        assert_eq!(plan.nodes[1].parent, Some(NodeId(0)));
        assert_eq!(plan.nodes[1].schema.as_deref(), Some("public"));
        assert_eq!(plan.nodes[1].relation.as_deref(), Some("users"));
        assert_eq!(plan.nodes[1].alias.as_deref(), Some("u"));
        assert_eq!(plan.nodes[1].depth, 1);
        assert_eq!(plan.nodes[1].cost.exclusive, Some(40.0));
        assert_eq!(plan.nodes[0].cost.exclusive, Some(10.0));
        assert_eq!(plan.nodes[0].cost.pct, 20.0);
        assert_eq!(plan.nodes[1].cost.pct, 80.0);
        assert!(
            plan.nodes[1]
                .details
                .iter()
                .any(|detail| detail.kind == DetailKind::Filter && detail.value == "(id > 5)")
        );
        assert!(
            plan.nodes[1]
                .details
                .iter()
                .any(|detail| detail.kind == DetailKind::Output && detail.value == "id, name")
        );
        assert!(!plan.raw_plan.contains("Parallel HashAggregate"));
        assert!(plan.raw_plan.starts_with('['));
    }

    #[test]
    fn actual_plan_computes_loops_gather_divisor_and_exclusive_time() {
        let json = r#"[
          {
            "Plan": {
              "Node Type": "Aggregate",
              "Strategy": "Hashed",
              "Startup Cost": 100.0,
              "Total Cost": 200.0,
              "Plan Rows": 10,
              "Actual Rows": 10,
              "Actual Loops": 1,
              "Actual Total Time": 9.0,
              "Plans": [
                {
                  "Node Type": "Gather",
                  "Startup Cost": 0.0,
                  "Total Cost": 80.0,
                  "Plan Rows": 100,
                  "Actual Rows": 100,
                  "Actual Loops": 1,
                  "Actual Total Time": 6.0,
                  "Workers Launched": 3,
                  "Parent Relationship": "Outer",
                  "Plans": [
                    {
                      "Node Type": "Seq Scan",
                      "Parallel Aware": true,
                      "Relation Name": "t",
                      "Startup Cost": 0.0,
                      "Total Cost": 50.0,
                      "Plan Rows": 25,
                      "Actual Rows": 25,
                      "Actual Loops": 4,
                      "Actual Total Time": 1.5,
                      "Rows Removed by Filter": 5,
                      "Parent Relationship": "Outer"
                    }
                  ]
                }
              ]
            },
            "Planning Time": 2.0,
            "Execution Time": 11.5
          }
        ]"#;
        let plan = parse_postgres_plan(json).unwrap();
        assert_eq!(plan.mode, ExplainMode::Actual);
        assert_eq!(plan.execution_ms, Some(11.5));

        let aggregate = node_by_operator(&plan, "HashAggregate");
        assert_eq!(aggregate.time.as_ref().unwrap().total_ms, 9.0);
        assert_eq!(aggregate.time.as_ref().unwrap().exclusive_ms, 3.0);
        assert_eq!(aggregate.rows.loops, Some(1.0));
        assert_eq!(aggregate.rows.actual_total, Some(10.0));
        assert_eq!(aggregate.rows.estimated_total, 10.0);

        let gather = node_by_operator(&plan, "Gather");
        // Gather's exclusive time subtracts its child Seq Scan time (1.5), not its own loops.
        assert_eq!(gather.time.as_ref().unwrap().total_ms, 6.0);
        assert_eq!(gather.time.as_ref().unwrap().exclusive_ms, 4.5);

        let scan = node_by_operator(&plan, "Parallel Seq Scan");
        assert_eq!(scan.time.as_ref().unwrap().total_ms, 1.5);
        assert_eq!(scan.time.as_ref().unwrap().exclusive_ms, 1.5);
        assert_eq!(scan.rows.loops, Some(4.0));
        assert_eq!(scan.rows.actual_total, Some(100.0));
        assert_eq!(scan.rows.estimated_total, 100.0);
        assert_eq!(scan.rows.removed_by_filter, Some(5.0));
        assert_eq!(scan.rows.scanned, Some(120.0));

        let sum: f32 = plan
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Operator)
            .map(|node| node.time.as_ref().unwrap().pct)
            .sum();
        assert!((sum - 100.0).abs() < 0.01);
    }

    #[test]
    fn cte_initplan_is_allocated_to_cte_scan_not_parent() {
        let json = r#"[
          {
            "Plan": {
              "Node Type": "Nested Loop",
              "Startup Cost": 0.0,
              "Total Cost": 100.0,
              "Plan Rows": 10,
              "Actual Rows": 10,
              "Actual Loops": 1,
              "Actual Total Time": 10.0,
              "Plans": [
                {
                  "Node Type": "CTE Scan",
                  "CTE Name": "recent",
                  "Parent Relationship": "Outer",
                  "Startup Cost": 0.0,
                  "Total Cost": 30.0,
                  "Plan Rows": 10,
                  "Actual Rows": 10,
                  "Actual Loops": 1,
                  "Actual Total Time": 4.0,
                  "Shared Hit Blocks": 10
                },
                {
                  "Node Type": "Seq Scan",
                  "Relation Name": "orders",
                  "Parent Relationship": "Inner",
                  "Startup Cost": 0.0,
                  "Total Cost": 20.0,
                  "Plan Rows": 10,
                  "Actual Rows": 10,
                  "Actual Loops": 1,
                  "Actual Total Time": 2.0,
                  "Shared Hit Blocks": 2
                },
                {
                  "Node Type": "Sort",
                  "Parent Relationship": "InitPlan",
                  "Subplan Name": "CTE recent",
                  "Startup Cost": 0.0,
                  "Total Cost": 10.0,
                  "Plan Rows": 10,
                  "Actual Rows": 10,
                  "Actual Loops": 1,
                  "Actual Total Time": 3.0,
                  "Shared Hit Blocks": 6
                }
              ]
            }
          }
        ]"#;
        let plan = parse_postgres_plan(json).unwrap();
        let nested = node_by_operator(&plan, "Nested Loop");
        let cte_scan = node_by_operator(&plan, "CTE Scan");
        let seq = node_by_operator(&plan, "Seq Scan");
        let sort = node_by_operator(&plan, "Sort");

        // Nested Loop subtracts the CTE InitPlan cost like any other child, but not its time:
        // CTE time belongs to the CTE Scan node.
        assert_eq!(nested.time.as_ref().unwrap().exclusive_ms, 4.0);
        assert_eq!(nested.cost.exclusive, Some(40.0));
        // CTE Scan allocates the CTE definition's time and I/O, but not its cost.
        assert_eq!(cte_scan.time.as_ref().unwrap().exclusive_ms, 1.0);
        assert_eq!(cte_scan.cost.exclusive, Some(30.0));
        assert_eq!(cte_scan.io.as_ref().and_then(|io| io.hit), Some(4));
        assert_eq!(seq.time.as_ref().unwrap().exclusive_ms, 2.0);
        assert_eq!(sort.time.as_ref().unwrap().exclusive_ms, 3.0);

        let total_time: f64 = plan
            .nodes
            .iter()
            .filter_map(|node| node.time.as_ref().map(|time| time.exclusive_ms))
            .sum();
        assert!((total_time - 10.0).abs() < 0.001);
    }

    #[test]
    fn never_executed_and_fractional_rows_and_spills() {
        let json = r#"[
          {
            "Plan": {
              "Node Type": "ModifyTable",
              "Operation": "Update",
              "Total Cost": 10.0,
              "Plan Rows": 0,
              "Actual Rows": 0,
              "Actual Loops": 0,
              "Actual Total Time": 0.0,
              "Plans": [
                {
                  "Node Type": "Sort",
                  "Parent Relationship": "Outer",
                  "Total Cost": 8.0,
                  "Plan Rows": 2.5,
                  "Actual Rows": 0.5,
                  "Actual Loops": 2,
                  "Actual Total Time": 1.25,
                  "Sort Space Type": "Disk",
                  "Sort Space Used": 512,
                  "Temp Written Blocks": 64,
                  "Rows Removed by Filter": 1
                },
                {
                  "Node Type": "Hash",
                  "Parent Relationship": "InitPlan",
                  "Subplan Name": "InitPlan 1 (returns $0)",
                  "Total Cost": 1.0,
                  "Plan Rows": 1,
                  "Actual Rows": 1,
                  "Actual Loops": 1,
                  "Actual Total Time": 0.2,
                  "Hash Batches": 4,
                  "Peak Memory Usage": 1024
                },
                {
                  "Node Type": "Aggregate",
                  "Strategy": "Hashed",
                  "Parent Relationship": "SubPlan",
                  "Subplan Name": "SubPlan 2",
                  "Total Cost": 1.0,
                  "Plan Rows": 1,
                  "Actual Rows": 1,
                  "Actual Loops": 1,
                  "Actual Total Time": 0.3,
                  "HashAgg Batches": 2
                }
              ]
            }
          }
        ]"#;
        let plan = parse_postgres_plan(json).unwrap();
        let modify = node_by_operator(&plan, "ModifyTable (Update)");
        assert_eq!(modify.rows.loops, Some(0.0));
        assert_eq!(modify.rows.estimated_total, 0.0);
        assert_eq!(modify.rows.actual_total, Some(0.0));
        assert!(
            modify
                .warnings
                .iter()
                .all(|warning| warning.kind != WarningKind::RowMisestimate)
        );

        let sort = node_by_operator(&plan, "Sort");
        assert_eq!(sort.rows.estimated_total, 5.0);
        assert_eq!(sort.rows.actual_total, Some(1.0));
        assert_eq!(sort.rows.scanned, Some(3.0));
        assert_eq!(sort.time.as_ref().unwrap().total_ms, 2.5);
        assert!(
            sort.warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::Spill)
        );
        // Spill reasons are merged into one warning per node.
        assert_eq!(
            sort.warnings
                .iter()
                .filter(|warning| warning.kind == WarningKind::Spill)
                .count(),
            1
        );

        let hash = node_by_operator(&plan, "Hash");
        assert!(
            hash.warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::Spill)
        );
        let agg = node_by_operator(&plan, "HashAggregate");
        assert!(
            agg.warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::Spill)
        );
    }

    #[test]
    fn plan_level_jit_and_triggers_are_info_warnings() {
        let json = r#"[
          {
            "Plan": {
              "Node Type": "Seq Scan",
              "Total Cost": 1.0,
              "Plan Rows": 1
            },
            "JIT": {"Functions": 1, "Timing": {"Generation": 0.1}},
            "Triggers": [{"Trigger Name": "trg_audit"}]
          }
        ]"#;
        let plan = parse_postgres_plan(json).unwrap();
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::Jit)
        );
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::Triggers
                    && warning.message.contains("trg_audit"))
        );
    }

    #[test]
    fn deeply_nested_json_returns_error_instead_of_panicking() {
        let mut json = String::new();
        for _ in 0..200 {
            json.push_str("{\"Plan\":{\"Plans\":[");
        }
        json.push_str("{\"Node Type\":\"Result\"}");
        for _ in 0..200 {
            json.push_str("]}");
        }
        assert!(parse_postgres_plan(&json).is_err());
        assert!(parse_postgres_plan("not json").is_err());
        assert!(parse_postgres_plan("{}").is_err());
    }
}
