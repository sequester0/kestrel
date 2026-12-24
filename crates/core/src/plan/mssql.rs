//! SQL Server Showplan XML parser.

use std::collections::HashSet;

use roxmltree::Node;

use crate::error::{CoreError, CoreResult};
use crate::plan::{
    DetailKind, ExecutionPlan, ExplainMode, MissingIndex, NodeId, NodeKind, PlanCost, PlanDetail,
    PlanFormat, PlanIo, PlanNode, PlanRows, PlanTime, PlanWarning, Severity, WarningKind,
    analyze_plan, raw_only_plan,
};
use crate::sql_guard::Dialect;
use crate::sql_util::quote_tsql_ident;

/// Parses one SQL Server Showplan XML document.
pub fn parse_mssql_showplan(xml: &str) -> CoreResult<ExecutionPlan> {
    parse_mssql_showplans(&[xml.to_string()])
}

/// Parses one or more SQL Server Showplan XML documents into a single plan.
///
/// Each `<QueryPlan>` becomes one synthetic statement root.
pub fn parse_mssql_showplans(docs: &[String]) -> CoreResult<ExecutionPlan> {
    let raw_plan = docs.join("\n");
    if docs.is_empty() {
        return Ok(raw_only_plan(
            raw_plan,
            PlanFormat::Xml,
            Dialect::TSql,
            ExplainMode::Estimated,
            "No query plan for this statement".to_string(),
        ));
    }

    let mut state = MssqlState::default();

    for doc_text in docs {
        let normalized = normalize_xml_for_roxmltree(doc_text);
        let document = roxmltree::Document::parse(&normalized)
            .map_err(|err| CoreError::Query(format!("invalid Showplan XML: {err}")))?;
        let root = document.root_element();
        let mut query_plans = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if local_name(node) == "QueryPlan" {
                query_plans.push(node);
            }
            push_children_rev(&mut stack, node);
        }
        for query_plan in query_plans {
            parse_query_plan(&mut state, query_plan);
        }
    }

    if state.roots.is_empty() {
        return Ok(raw_only_plan(
            raw_plan,
            PlanFormat::Xml,
            Dialect::TSql,
            ExplainMode::Estimated,
            "No query plan for this statement".to_string(),
        ));
    }

    finalize_plan(&mut state);

    let mut missing_indexes = state.missing_indexes;
    missing_indexes.sort_by(|left, right| right.impact_pct.total_cmp(&left.impact_pct));
    let mut seen = HashSet::new();
    missing_indexes.retain(|index| seen.insert(index.create_sql.clone()));

    let mode = if state.actual_found {
        ExplainMode::Actual
    } else {
        ExplainMode::Estimated
    };

    let mut plan = ExecutionPlan {
        mode,
        dialect: Dialect::TSql,
        nodes: state.nodes,
        roots: state.roots,
        total_cost: state.total_cost,
        execution_ms: state.execution_ms,
        planning_ms: None,
        warnings: state.warnings,
        bottlenecks: Vec::new(),
        missing_indexes,
        raw_plan,
        raw_format: PlanFormat::Xml,
        parse_error: None,
    };
    analyze_plan(&mut plan);
    Ok(plan)
}

#[derive(Default)]
struct MssqlState {
    nodes: Vec<PlanNode>,
    roots: Vec<NodeId>,
    warnings: Vec<PlanWarning>,
    missing_indexes: Vec<MissingIndex>,
    total_cost: Option<f64>,
    execution_ms: Option<f64>,
    actual_found: bool,
    elapsed_ms: Vec<Option<f64>>,
    is_batch: Vec<bool>,
}

fn parse_query_plan(state: &mut MssqlState, query_plan: Node<'_, '_>) {
    let statement_ancestor = query_plan
        .ancestors()
        .skip(1)
        .find(|ancestor| ancestor.is_element() && local_name(*ancestor).starts_with("Stmt"));
    let statement_text = statement_ancestor
        .and_then(|ancestor| ancestor.attribute("StatementText"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let statement_cost =
        statement_ancestor.and_then(|ancestor| parse_f64_attr(ancestor, "StatementSubTreeCost"));
    if let Some(cost) = statement_cost {
        state.total_cost = Some(state.total_cost.unwrap_or(0.0) + cost);
    }

    let statement_id = NodeId(state.nodes.len() as u32);
    let operator = if statement_text.is_empty() {
        "Statement".to_string()
    } else {
        statement_text.clone()
    };
    let mut details = Vec::new();
    if !statement_text.is_empty() {
        details.push(PlanDetail::new(
            DetailKind::Other,
            "StatementText",
            statement_text,
        ));
    }
    let statement_node = PlanNode {
        id: statement_id,
        parent: None,
        children: Vec::new(),
        depth: 0,
        kind: NodeKind::Statement,
        operator,
        logical_op: None,
        schema: None,
        relation: None,
        index: None,
        alias: None,
        parallel: false,
        cost: PlanCost {
            startup: None,
            total: statement_cost,
            exclusive: statement_cost,
            pct: 0.0,
        },
        rows: PlanRows::default(),
        time: None,
        io: None,
        details,
        warnings: Vec::new(),
    };
    state.nodes.push(statement_node);
    state.elapsed_ms.push(None);
    state.is_batch.push(false);
    state.roots.push(statement_id);

    let mut stack = Vec::new();
    push_children_rev(&mut stack, query_plan);
    let mut top_relops = Vec::new();
    let mut statement_warnings = Vec::new();
    while let Some(node) = stack.pop() {
        match local_name(node) {
            "RelOp" => {
                top_relops.push(node);
                continue;
            }
            "Warnings" => {
                statement_warnings.extend(parse_warnings_element(node));
                continue;
            }
            "MemoryGrantInfo" => {
                if let Some(warning) = memory_grant_warning(node) {
                    state.warnings.push(warning);
                }
                continue;
            }
            "MemoryGrantWarning" => {
                state
                    .warnings
                    .push(memory_grant_warning(node).unwrap_or_else(|| {
                        PlanWarning::new(
                            WarningKind::MemoryGrant,
                            Severity::Warning,
                            "Memory grant warning",
                        )
                    }));
                continue;
            }
            "QueryTimeStats" => {
                if let Some(elapsed) = parse_f64_attr(node, "ElapsedTime") {
                    state.execution_ms = Some(state.execution_ms.unwrap_or(0.0) + elapsed);
                }
                continue;
            }
            _ => {
                push_children_rev(&mut stack, node);
            }
        }
    }
    state.nodes[statement_id.0 as usize].warnings = statement_warnings;

    // Missing index recommendations may live under QueryPlan or a RelOp; scan the whole
    // QueryPlan subtree once.
    collect_missing_indexes(query_plan, &mut state.missing_indexes);

    for relop in top_relops {
        let _ = build_relop_tree(state, relop, statement_id, 1);
    }
}

fn build_relop_tree<'a, 'input>(
    state: &mut MssqlState,
    root_relop: Node<'a, 'input>,
    parent: NodeId,
    depth: u16,
) -> NodeId {
    let root_id = NodeId(state.nodes.len() as u32);
    let mut stack: Vec<(Node<'a, 'input>, NodeId, u16)> = vec![(root_relop, parent, depth)];

    while let Some((relop_xml, parent_id, node_depth)) = stack.pop() {
        let scope = scan_relop_scope(relop_xml);
        if scope.runtime.present {
            state.actual_found = true;
        }

        let physical_op = relop_xml.attribute("PhysicalOp").unwrap_or_default();
        let logical_op = relop_xml
            .attribute("LogicalOp")
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let operator = if physical_op == "RID Lookup" {
            "RID Lookup".to_string()
        } else if scope.lookup {
            "Key Lookup".to_string()
        } else if !physical_op.is_empty() {
            physical_op.to_string()
        } else {
            logical_op.clone().unwrap_or_else(|| "Unknown".to_string())
        };

        let parallel = parse_bool_attr(relop_xml, "Parallel");
        let estimate_rows = parse_f64_attr(relop_xml, "EstimateRows").unwrap_or(0.0);
        let estimate_rebinds = parse_f64_attr(relop_xml, "EstimateRebinds").unwrap_or(0.0);
        let estimate_rewinds = parse_f64_attr(relop_xml, "EstimateRewinds").unwrap_or(0.0);
        let executions = scope.runtime.executions;

        let serial_actual = !parallel && (executions.is_some() || scope.runtime.present);
        let estimated_total = if serial_actual {
            estimate_rows * executions.unwrap_or(1.0).max(1.0)
        } else {
            estimate_rows * (estimate_rebinds + estimate_rewinds + 1.0)
        };

        let logical_reads = scope.runtime.logical_reads;
        let physical_reads = scope.runtime.physical_reads;
        let io = if logical_reads.is_some() || physical_reads.is_some() {
            Some(PlanIo {
                hit: logical_reads
                    .map(|logical| logical.saturating_sub(physical_reads.unwrap_or(0))),
                read: physical_reads,
                dirtied: None,
                written: None,
                temp_read: None,
                temp_written: None,
            })
        } else {
            None
        };

        let is_batch = scope.runtime.batch_mode;
        let scanned = if scope.runtime.present {
            scope.runtime.rows_read
        } else {
            parse_f64_attr(relop_xml, "EstimatedRowsRead")
        };

        let node_id = NodeId(state.nodes.len() as u32);
        let node = PlanNode {
            id: node_id,
            parent: Some(parent_id),
            children: Vec::new(),
            depth: node_depth,
            kind: NodeKind::Operator,
            operator,
            logical_op,
            schema: scope
                .object
                .as_ref()
                .and_then(|object| object.schema.clone()),
            relation: scope
                .object
                .as_ref()
                .and_then(|object| object.relation.clone()),
            index: scope
                .object
                .as_ref()
                .and_then(|object| object.index.clone()),
            alias: scope
                .object
                .as_ref()
                .and_then(|object| object.alias.clone()),
            parallel,
            cost: PlanCost {
                startup: None,
                total: parse_f64_attr(relop_xml, "EstimatedTotalSubtreeCost"),
                exclusive: None,
                pct: 0.0,
            },
            rows: PlanRows {
                estimated: estimate_rows,
                estimated_total,
                actual_total: scope.runtime.rows,
                loops: executions,
                scanned,
                removed_by_filter: None,
            },
            time: None,
            io,
            details: scope.details,
            warnings: scope.warnings,
        };

        state.nodes.push(node);
        state.elapsed_ms.push(scope.runtime.elapsed_max);
        state.is_batch.push(is_batch);
        state.nodes[parent_id.0 as usize].children.push(node_id);

        for child in scope.child_relops.into_iter().rev() {
            stack.push((child, node_id, node_depth.saturating_add(1)));
        }
    }

    root_id
}

fn finalize_plan(state: &mut MssqlState) {
    for index in 0..state.nodes.len() {
        if state.nodes[index].kind != NodeKind::Operator {
            continue;
        }
        let Some(total) = state.nodes[index].cost.total else {
            continue;
        };
        let children_total: f64 = state.nodes[index]
            .children
            .iter()
            .filter_map(|child| state.nodes[child.0 as usize].cost.total)
            .sum();
        state.nodes[index].cost.exclusive = Some((total - children_total).max(0.0));
    }

    for index in (0..state.nodes.len()).rev() {
        let Some(elapsed) = state.elapsed_ms[index] else {
            continue;
        };
        let children_inclusive: f64 = state.nodes[index]
            .children
            .iter()
            .filter_map(|child| {
                state.nodes[child.0 as usize]
                    .time
                    .as_ref()
                    .map(|time| time.total_ms)
            })
            .sum();
        let (total_ms, exclusive_ms) = if state.is_batch[index] {
            (elapsed + children_inclusive, elapsed)
        } else {
            (elapsed, (elapsed - children_inclusive).max(0.0))
        };
        state.nodes[index].time = Some(PlanTime {
            total_ms,
            exclusive_ms,
            pct: 0.0,
        });
    }
}

struct RelopScope<'a, 'input> {
    child_relops: Vec<Node<'a, 'input>>,
    runtime: RuntimeAccum,
    lookup: bool,
    object: Option<ObjectInfo>,
    details: Vec<PlanDetail>,
    warnings: Vec<PlanWarning>,
}

#[derive(Default, Clone)]
struct RuntimeAccum {
    present: bool,
    batch_mode: bool,
    rows: Option<f64>,
    rows_read: Option<f64>,
    executions: Option<f64>,
    logical_reads: Option<u64>,
    physical_reads: Option<u64>,
    elapsed_max: Option<f64>,
}

#[derive(Default)]
struct ObjectInfo {
    schema: Option<String>,
    relation: Option<String>,
    index: Option<String>,
    alias: Option<String>,
}

fn scan_relop_scope<'a, 'input>(relop: Node<'a, 'input>) -> RelopScope<'a, 'input> {
    let mut scope = RelopScope {
        child_relops: Vec::new(),
        runtime: RuntimeAccum::default(),
        lookup: false,
        object: None,
        details: Vec::new(),
        warnings: Vec::new(),
    };

    let mut stack = Vec::new();
    push_children_rev(&mut stack, relop);

    while let Some(node) = stack.pop() {
        match local_name(node) {
            "RelOp" => {
                // Never cross into a nested RelOp: its contents belong to that child operator.
                scope.child_relops.push(node);
            }
            "Warnings" => {
                scope.warnings.extend(parse_warnings_element(node));
            }
            "RunTimeCountersPerThread" => {
                accumulate_counter(&mut scope.runtime, node);
            }
            "Object" => {
                if scope.object.is_none() || object_is_empty(scope.object.as_ref()) {
                    let object = parse_object(node);
                    if !object_is_empty(Some(&object)) {
                        scope.object = Some(object);
                    }
                }
            }
            "IndexScan" => {
                if node.attribute("Lookup").is_some_and(|value| {
                    value.eq_ignore_ascii_case("1") || value.eq_ignore_ascii_case("true")
                }) {
                    scope.lookup = true;
                }
                push_children_rev(&mut stack, node);
            }
            "Predicate" => {
                let value = extract_expression(node);
                if !value.is_empty() {
                    scope
                        .details
                        .push(PlanDetail::new(DetailKind::Filter, "Predicate", value));
                }
            }
            "ProbeResidual" => {
                let value = extract_expression(node);
                if !value.is_empty() {
                    scope.details.push(PlanDetail::new(
                        DetailKind::Filter,
                        "Probe Residual",
                        value,
                    ));
                }
            }
            "SeekPredicates" => {
                let value = extract_expression(node);
                if !value.is_empty() {
                    scope.details.push(PlanDetail::new(
                        DetailKind::IndexCond,
                        "Seek Predicates",
                        value,
                    ));
                }
            }
            "OutputList" => {
                let value = collect_column_names(node);
                if !value.is_empty() {
                    scope
                        .details
                        .push(PlanDetail::new(DetailKind::Output, "Output", value));
                }
            }
            "OrderBy" => {
                let value = collect_column_names(node);
                if !value.is_empty() {
                    scope
                        .details
                        .push(PlanDetail::new(DetailKind::SortKey, "Order By", value));
                }
            }
            "GroupBy" => {
                let value = collect_column_names(node);
                if !value.is_empty() {
                    scope
                        .details
                        .push(PlanDetail::new(DetailKind::GroupKey, "Group By", value));
                }
            }
            "MemoryGrantInfo" => {
                if let Some(warning) = memory_grant_warning(node) {
                    scope.warnings.push(warning);
                }
            }
            "MemoryGrantWarning" => {
                scope
                    .warnings
                    .push(memory_grant_warning(node).unwrap_or_else(|| {
                        PlanWarning::new(
                            WarningKind::MemoryGrant,
                            Severity::Warning,
                            "Memory grant warning",
                        )
                    }));
            }
            _ => push_children_rev(&mut stack, node),
        }
    }

    scope
}

fn object_is_empty(object: Option<&ObjectInfo>) -> bool {
    let Some(object) = object else {
        return true;
    };
    object.schema.is_none()
        && object.relation.is_none()
        && object.index.is_none()
        && object.alias.is_none()
}

fn parse_object(node: Node<'_, '_>) -> ObjectInfo {
    let clean = |name: &str| {
        let value = unbracket_ident(node.attribute(name).unwrap_or_default());
        if value.is_empty() { None } else { Some(value) }
    };
    ObjectInfo {
        schema: clean("Schema"),
        relation: clean("Table"),
        index: clean("Index"),
        alias: clean("Alias"),
    }
}

fn accumulate_counter(runtime: &mut RuntimeAccum, node: Node<'_, '_>) {
    runtime.present = true;
    if node
        .attribute("ActualExecutionMode")
        .is_some_and(|mode| mode.eq_ignore_ascii_case("Batch"))
    {
        runtime.batch_mode = true;
    }
    if let Some(value) = parse_f64_attr(node, "ActualRows") {
        runtime.rows = Some(runtime.rows.unwrap_or(0.0) + value);
    }
    if let Some(value) = parse_f64_attr(node, "ActualRowsRead") {
        runtime.rows_read = Some(runtime.rows_read.unwrap_or(0.0) + value);
    }
    if let Some(value) = parse_f64_attr(node, "ActualExecutions") {
        runtime.executions = Some(runtime.executions.unwrap_or(0.0) + value);
    }
    if let Some(value) = parse_u64_attr(node, "ActualLogicalReads") {
        runtime.logical_reads = Some(runtime.logical_reads.unwrap_or(0) + value);
    }
    if let Some(value) = parse_u64_attr(node, "ActualPhysicalReads") {
        runtime.physical_reads = Some(runtime.physical_reads.unwrap_or(0) + value);
    }
    if let Some(value) = parse_f64_attr(node, "ActualElapsedms") {
        runtime.elapsed_max = Some(match runtime.elapsed_max {
            Some(current) => current.max(value),
            None => value,
        });
    }
}

fn parse_warnings_element(warnings_node: Node<'_, '_>) -> Vec<PlanWarning> {
    let mut warnings = Vec::new();
    let mut stack = Vec::new();
    push_children_rev(&mut stack, warnings_node);

    while let Some(node) = stack.pop() {
        match local_name(node) {
            "SpillToTempDb" => {
                let mut message = "Spill to tempdb".to_string();
                if let Some(level) = node
                    .attribute("SpillLevel")
                    .filter(|value| !value.is_empty())
                {
                    message.push_str(&format!(" (level {level})"));
                }
                warnings.push(PlanWarning::new(
                    WarningKind::Spill,
                    Severity::Warning,
                    message,
                ));
            }
            "SortSpillDetails" => {
                warnings.push(PlanWarning::new(
                    WarningKind::Spill,
                    Severity::Warning,
                    spill_detail_message("Sort spill details", node),
                ));
            }
            "HashSpillDetails" => {
                warnings.push(PlanWarning::new(
                    WarningKind::Spill,
                    Severity::Warning,
                    spill_detail_message("Hash spill details", node),
                ));
            }
            "ExchangeSpillDetails" => {
                warnings.push(PlanWarning::new(
                    WarningKind::Spill,
                    Severity::Warning,
                    spill_detail_message("Exchange spill details", node),
                ));
            }
            "NoJoinPredicate" => {
                warnings.push(PlanWarning::new(
                    WarningKind::NoJoinPredicate,
                    Severity::Warning,
                    "No join predicate (possible Cartesian product)",
                ));
            }
            "ColumnsWithNoStatistics" => {
                let columns = collect_warning_columns(node);
                let message = if columns.is_empty() {
                    "Columns have no statistics".to_string()
                } else {
                    format!("Columns have no statistics: {}", columns.join(", "))
                };
                warnings.push(PlanWarning::new(
                    WarningKind::MissingStatistics,
                    Severity::Warning,
                    message,
                ));
            }
            "PlanAffectingConvert" => {
                let issue = node.attribute("ConvertIssue").unwrap_or_default().trim();
                let severity = if issue.eq_ignore_ascii_case("Seek Plan") {
                    Severity::Critical
                } else {
                    Severity::Warning
                };
                let expression = node
                    .attribute("Expression")
                    .filter(|value| !value.is_empty())
                    .unwrap_or("unknown expression");
                let message = if issue.is_empty() {
                    format!("Plan-affecting conversion on {expression}")
                } else {
                    format!("Plan-affecting conversion ({issue}) on {expression}")
                };
                warnings.push(PlanWarning::new(
                    WarningKind::ImplicitConversion,
                    severity,
                    message,
                ));
            }
            "MemoryGrantWarning" => {
                warnings.push(memory_grant_warning(node).unwrap_or_else(|| {
                    PlanWarning::new(
                        WarningKind::MemoryGrant,
                        Severity::Warning,
                        "Memory grant warning",
                    )
                }));
            }
            _ => push_children_rev(&mut stack, node),
        }
    }
    warnings
}

fn spill_detail_message(label: &str, node: Node<'_, '_>) -> String {
    let mut parts = Vec::new();
    for attribute in [
        "GrantedMemoryKb",
        "UsedMemoryKb",
        "WritesToTempDb",
        "ReadsFromTempDb",
    ] {
        if let Some(value) = node.attribute(attribute).filter(|value| !value.is_empty()) {
            parts.push(format!("{attribute}={value}"));
        }
    }
    if parts.is_empty() {
        label.to_string()
    } else {
        format!("{label} ({})", parts.join(", "))
    }
}

fn memory_grant_warning(node: Node<'_, '_>) -> Option<PlanWarning> {
    if local_name(node) == "MemoryGrantWarning" {
        let detail = node
            .attribute("Value")
            .or_else(|| node.attribute("MemoryGrantWarning"))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| node.text().map(str::trim).filter(|value| !value.is_empty()))
            .unwrap_or("Memory grant warning");
        return Some(PlanWarning::new(
            WarningKind::MemoryGrant,
            Severity::Warning,
            format!("Memory grant warning: {detail}"),
        ));
    }
    let value = node
        .attribute("MemoryGrantWarning")
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    Some(PlanWarning::new(
        WarningKind::MemoryGrant,
        Severity::Warning,
        format!("Memory grant warning: {value}"),
    ))
}

fn collect_warning_columns(node: Node<'_, '_>) -> Vec<String> {
    let mut columns = Vec::new();
    let mut stack = Vec::new();
    push_children_rev(&mut stack, node);
    while let Some(element) = stack.pop() {
        if local_name(element) == "ColumnReference" {
            if let Some(column) = element.attribute("Column") {
                let cleaned = unbracket_ident(column);
                if !cleaned.is_empty() {
                    columns.push(cleaned);
                }
            }
            continue;
        }
        push_children_rev(&mut stack, element);
    }
    columns
}

fn extract_expression(root: Node<'_, '_>) -> String {
    let mut expressions: Vec<String> = Vec::new();
    let mut text_parts = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_element() && local_name(node) == "RelOp" {
            continue;
        }
        if let Some(scalar) = node
            .attribute("ScalarString")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            && !expressions.iter().any(|existing| existing == scalar)
        {
            expressions.push(scalar.to_string());
        }
        if let Some(text) = node.text().map(str::trim).filter(|value| !value.is_empty()) {
            text_parts.push(text.to_string());
        }
        let children: Vec<_> = node.children().filter(Node::is_element).collect();
        stack.extend(children.into_iter().rev());
    }
    if !expressions.is_empty() {
        return expressions.join(" AND ");
    }
    text_parts.reverse();
    text_parts.join(" ")
}

fn collect_column_names(root: Node<'_, '_>) -> String {
    let mut columns = Vec::new();
    let mut stack = Vec::new();
    push_children_rev(&mut stack, root);
    while let Some(node) = stack.pop() {
        if local_name(node) == "RelOp" {
            continue;
        }
        if local_name(node) == "ColumnReference" {
            if let Some(column) = node.attribute("Column") {
                let cleaned = unbracket_ident(column);
                if !cleaned.is_empty() && !columns.contains(&cleaned) {
                    columns.push(cleaned);
                }
            }
            continue;
        }
        push_children_rev(&mut stack, node);
    }
    columns.join(", ")
}

fn collect_missing_indexes(query_plan: Node<'_, '_>, out: &mut Vec<MissingIndex>) {
    let mut stack = Vec::new();
    push_children_rev(&mut stack, query_plan);
    while let Some(node) = stack.pop() {
        if local_name(node) == "MissingIndexGroup" {
            parse_missing_index_group(node, out);
            continue;
        }
        push_children_rev(&mut stack, node);
    }
}

fn parse_missing_index_group(group: Node<'_, '_>, out: &mut Vec<MissingIndex>) {
    let impact_pct = parse_f64_attr(group, "Impact").unwrap_or(0.0);
    let mut stack = Vec::new();
    push_children_rev(&mut stack, group);
    while let Some(node) = stack.pop() {
        if local_name(node) == "MissingIndex" {
            if let Some(index) = parse_missing_index(node, impact_pct) {
                out.push(index);
            }
            continue;
        }
        push_children_rev(&mut stack, node);
    }
}

fn parse_missing_index(node: Node<'_, '_>, impact_pct: f64) -> Option<MissingIndex> {
    let database = clean_optional_name(node.attribute("Database"));
    let schema = clean_optional_name(node.attribute("Schema"));
    let table = unbracket_ident(node.attribute("Table").unwrap_or_default());
    if table.is_empty() {
        return None;
    }

    let mut equality = Vec::new();
    let mut inequality = Vec::new();
    let mut include = Vec::new();

    for child in node.children().filter(Node::is_element) {
        if local_name(child) != "ColumnGroup" {
            continue;
        }
        let usage = child.attribute("Usage").unwrap_or_default();
        let mut columns = Vec::new();
        let mut stack = Vec::new();
        push_children_rev(&mut stack, child);
        while let Some(column_node) = stack.pop() {
            if local_name(column_node) == "Column" {
                let name = unbracket_ident(column_node.attribute("Name").unwrap_or_default());
                if !name.is_empty() {
                    columns.push(name);
                }
                continue;
            }
            push_children_rev(&mut stack, column_node);
        }
        if usage.eq_ignore_ascii_case("EQUALITY") {
            equality.extend(columns);
        } else if usage.eq_ignore_ascii_case("INEQUALITY") {
            inequality.extend(columns);
        } else if usage.eq_ignore_ascii_case("INCLUDE") {
            include.extend(columns);
        }
    }

    let mut key_columns = equality.clone();
    key_columns.extend(inequality.iter().cloned());
    if key_columns.is_empty() {
        return None;
    }

    let index_name: String = format!("IX_{}_{}", table, key_columns.join("_"))
        .chars()
        .take(128)
        .collect();
    let table_reference = match schema.as_deref() {
        Some(schema) if !schema.is_empty() => {
            format!("{}.{}", quote_tsql_ident(schema), quote_tsql_ident(&table))
        }
        _ => quote_tsql_ident(&table),
    };
    let key_sql = key_columns
        .iter()
        .map(|column| quote_tsql_ident(column))
        .collect::<Vec<_>>()
        .join(", ");
    let include_sql = if include.is_empty() {
        String::new()
    } else {
        let columns = include
            .iter()
            .map(|column| quote_tsql_ident(column))
            .collect::<Vec<_>>()
            .join(", ");
        format!(" INCLUDE ({columns})")
    };
    let create_sql = format!(
        "CREATE NONCLUSTERED INDEX {} ON {} ({}){};",
        quote_tsql_ident(&index_name),
        table_reference,
        key_sql,
        include_sql
    );

    Some(MissingIndex {
        impact_pct,
        database,
        schema,
        table,
        equality,
        inequality,
        include,
        create_sql,
    })
}

fn clean_optional_name(value: Option<&str>) -> Option<String> {
    let cleaned = unbracket_ident(value.unwrap_or_default());
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn unbracket_ident(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('[') && trimmed.ends_with(']') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == ']' && chars.peek() == Some(&']') {
                chars.next();
                out.push(']');
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn normalize_xml_for_roxmltree(input: &str) -> String {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let leading_len = text.len() - text.trim_start().len();
    let rest = &text[leading_len..];
    if rest.starts_with("<?xml")
        && let Some(end) = rest.find("?>")
    {
        let declaration = &rest[..end + 2];
        let rewritten = rewrite_declaration_encoding(declaration);
        if rewritten != declaration {
            let mut output = String::with_capacity(text.len() + 8);
            output.push_str(&text[..leading_len]);
            output.push_str(&rewritten);
            output.push_str(&rest[end + 2..]);
            return output;
        }
    }
    text.to_string()
}

fn rewrite_declaration_encoding(declaration: &str) -> String {
    let lower = declaration.to_ascii_lowercase();
    let Some(position) = lower.find("encoding") else {
        return declaration.to_string();
    };
    let after_name = position + "encoding".len();
    let bytes = declaration.as_bytes();
    let mut cursor = after_name;
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    if cursor >= bytes.len() || bytes[cursor] != b'=' {
        return declaration.to_string();
    }
    cursor += 1;
    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    if cursor >= bytes.len() || (bytes[cursor] != b'"' && bytes[cursor] != b'\'') {
        return declaration.to_string();
    }
    let quote = bytes[cursor];
    cursor += 1;
    let value_start = cursor;
    let Some(rel_end) = bytes[cursor..].iter().position(|byte| *byte == quote) else {
        return declaration.to_string();
    };
    let value_end = cursor + rel_end;
    let mut output = String::with_capacity(declaration.len());
    output.push_str(&declaration[..value_start]);
    output.push_str("utf-8");
    output.push_str(&declaration[value_end..]);
    output
}

fn local_name<'a, 'input>(node: Node<'a, 'input>) -> &'a str {
    node.tag_name().name()
}

fn push_children_rev<'a, 'input>(stack: &mut Vec<Node<'a, 'input>>, parent: Node<'a, 'input>) {
    let children: Vec<_> = parent.children().filter(Node::is_element).collect();
    stack.extend(children.into_iter().rev());
}

fn parse_f64_attr(node: Node<'_, '_>, name: &str) -> Option<f64> {
    node.attribute(name).and_then(parse_f64_str)
}

fn parse_f64_str(value: &str) -> Option<f64> {
    let parsed = value.trim().parse::<f64>().ok()?;
    parsed.is_finite().then_some(parsed)
}

fn parse_u64_attr(node: Node<'_, '_>, name: &str) -> Option<u64> {
    let raw = node.attribute(name)?.trim();
    raw.parse::<u64>().ok().or_else(|| {
        let parsed = raw.parse::<f64>().ok()?;
        (parsed.is_finite() && parsed >= 0.0).then_some(parsed.round() as u64)
    })
}

fn parse_bool_attr(node: Node<'_, '_>, name: &str) -> bool {
    node.attribute(name).is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE_XML: &str = r#"<?xml version="1.0" encoding="utf-16"?>
<ShowPlanXML xmlns="http://schemas.microsoft.com/sqlserver/2004/07/showplan">
  <BatchSequence>
    <Batch>
      <Statements>
        <StmtSimple StatementText="SELECT * FROM dbo.Users" StatementSubTreeCost="1.25">
          <QueryPlan>
            <MemoryGrantInfo MemoryGrantWarning="GrantedMemoryExceeded" />
            <Warnings>
              <NoJoinPredicate />
              <PlanAffectingConvert ConvertIssue="Seek Plan" Expression="CONVERT(int, x)" />
              <PlanAffectingConvert ConvertIssue="Cardinality Estimate" Expression="CONVERT(int, y)" />
            </Warnings>
            <RelOp NodeId="0" PhysicalOp="Clustered Index Scan" LogicalOp="Clustered Index Scan" EstimateRows="100" EstimateRebinds="0" EstimateRewinds="0" EstimatedTotalSubtreeCost="1.25" Parallel="0">
              <OutputList>
                <ColumnReference Column="[Id]" />
                <ColumnReference Column="[Name]" />
              </OutputList>
              <RunTimeInformation>
                <RunTimeCountersPerThread Thread="0" ActualRows="90" ActualExecutions="1" ActualElapsedms="7" ActualLogicalReads="12" ActualPhysicalReads="2" ActualExecutionMode="Row" />
                <RunTimeCountersPerThread Thread="1" ActualRows="10" ActualExecutions="1" ActualElapsedms="5" ActualLogicalReads="8" ActualPhysicalReads="1" ActualExecutionMode="Row" />
              </RunTimeInformation>
              <IndexScan Ordered="0" Lookup="1">
                <Object Database="[TestDb]" Schema="[dbo]" Table="[Users]" Index="[PK_Users]" Alias="[u]" />
                <Predicate>
                  <ScalarOperator ScalarString="[u].[Id]=(1)" />
                </Predicate>
              </IndexScan>
            </RelOp>
          </QueryPlan>
        </StmtSimple>
      </Statements>
    </Batch>
  </BatchSequence>
</ShowPlanXML>"#;

    #[test]
    fn parses_utf16_declaration_actual_plan_warnings_and_counters() {
        let plan = parse_mssql_showplan(SIMPLE_XML).unwrap();
        assert_eq!(plan.mode, ExplainMode::Actual);
        assert_eq!(plan.dialect, Dialect::TSql);
        assert_eq!(plan.raw_plan, SIMPLE_XML);
        assert_eq!(plan.total_cost, Some(1.25));
        assert!(plan.roots.len() == 1);

        let statement = &plan.nodes[0];
        assert_eq!(statement.kind, NodeKind::Statement);
        assert!(statement.operator.contains("SELECT * FROM dbo.Users"));
        assert_eq!(statement.cost.total, Some(1.25));
        assert_eq!(
            statement
                .warnings
                .iter()
                .filter(|warning| warning.kind == WarningKind::ImplicitConversion)
                .count(),
            2
        );
        assert!(statement.warnings.iter().any(|warning| {
            warning.kind == WarningKind::ImplicitConversion
                && warning.severity == Severity::Critical
        }));
        assert!(statement.warnings.iter().any(|warning| {
            warning.kind == WarningKind::ImplicitConversion && warning.severity == Severity::Warning
        }));
        assert!(
            plan.warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::MemoryGrant)
        );

        let operator = &plan.nodes[1];
        assert_eq!(operator.operator, "Key Lookup");
        assert_eq!(operator.logical_op.as_deref(), Some("Clustered Index Scan"));
        assert_eq!(operator.relation.as_deref(), Some("Users"));
        assert_eq!(operator.schema.as_deref(), Some("dbo"));
        assert_eq!(operator.alias.as_deref(), Some("u"));
        assert_eq!(operator.parent, Some(NodeId(0)));
        assert_eq!(operator.depth, 1);
        assert_eq!(operator.rows.actual_total, Some(100.0));
        assert_eq!(operator.rows.loops, Some(2.0));
        // Serial actual estimate is multiplied by total actual executions across threads.
        assert_eq!(operator.rows.estimated_total, 200.0);
        assert_eq!(operator.time.as_ref().unwrap().total_ms, 7.0);
        assert_eq!(operator.time.as_ref().unwrap().exclusive_ms, 7.0);
        let io = operator.io.as_ref().unwrap();
        assert_eq!(io.hit, Some(17));
        assert_eq!(io.read, Some(3));
        assert!(
            operator
                .details
                .iter()
                .any(|detail| detail.kind == DetailKind::Output && detail.value == "Id, Name")
        );
        assert!(
            operator
                .details
                .iter()
                .any(|detail| detail.kind == DetailKind::Filter && detail.value.contains("Id"))
        );
    }

    #[test]
    fn row_and_batch_time_math_uses_children_and_thread_max() {
        let xml = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT 1" StatementSubTreeCost="10">
            <QueryPlan>
              <RelOp PhysicalOp="Hash Match" EstimateRows="10" EstimatedTotalSubtreeCost="10" Parallel="1">
                <RunTimeInformation>
                  <RunTimeCountersPerThread Thread="0" ActualRows="10" ActualExecutions="1" ActualElapsedms="9" ActualExecutionMode="Row" />
                  <RunTimeCountersPerThread Thread="1" ActualRows="5" ActualExecutions="1" ActualElapsedms="6" ActualExecutionMode="Row" />
                </RunTimeInformation>
                <RelOp PhysicalOp="Table Scan" EstimateRows="5" EstimatedTotalSubtreeCost="7" Parallel="1">
                  <RunTimeInformation>
                    <RunTimeCountersPerThread Thread="0" ActualRows="5" ActualExecutions="1" ActualElapsedms="4" ActualExecutionMode="Batch" />
                  </RunTimeInformation>
                </RelOp>
              </RelOp>
            </QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplan(xml).unwrap();
        let hash = plan
            .nodes
            .iter()
            .find(|node| node.operator == "Hash Match")
            .unwrap();
        let scan = plan
            .nodes
            .iter()
            .find(|node| node.operator == "Table Scan")
            .unwrap();
        assert!(hash.parallel);
        // Parallel estimated total uses EstimateRebinds + EstimateRewinds + 1.
        assert_eq!(hash.rows.estimated_total, 10.0);
        // Row execution mode: elapsed is inclusive, subtract child inclusive.
        assert_eq!(hash.time.as_ref().unwrap().total_ms, 9.0);
        assert_eq!(hash.time.as_ref().unwrap().exclusive_ms, 5.0);
        // Batch execution mode: elapsed is already exclusive, add child inclusive.
        assert_eq!(scan.time.as_ref().unwrap().exclusive_ms, 4.0);
        assert_eq!(scan.time.as_ref().unwrap().total_ms, 4.0);
    }

    #[test]
    fn nested_relop_scoping_does_not_absorb_child_objects_or_predicates() {
        let xml = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT * FROM outer_t" StatementSubTreeCost="20">
            <QueryPlan>
              <RelOp PhysicalOp="Nested Loops" LogicalOp="Inner Join" EstimateRows="10" EstimatedTotalSubtreeCost="20">
                <Predicate><ScalarOperator ScalarString="outer_id = inner_id" /></Predicate>
                <RelOp PhysicalOp="Clustered Index Scan" EstimateRows="5" EstimatedTotalSubtreeCost="8">
                  <IndexScan>
                    <Object Schema="dbo" Table="outer_t" Index="PK_outer" />
                    <Predicate><ScalarOperator ScalarString="outer_id &gt; 0" /></Predicate>
                  </IndexScan>
                </RelOp>
                <RelOp PhysicalOp="Table Scan" EstimateRows="5" EstimatedTotalSubtreeCost="9">
                  <TableScan>
                    <Object Schema="dbo" Table="inner_t" />
                    <Predicate><ScalarOperator ScalarString="inner_id &lt; 5" /></Predicate>
                  </TableScan>
                </RelOp>
              </RelOp>
            </QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplan(xml).unwrap();
        let root = plan
            .nodes
            .iter()
            .find(|node| node.operator == "Nested Loops")
            .unwrap();
        assert_eq!(root.children.len(), 2);
        assert!(root.relation.is_none());
        assert!(
            root.details
                .iter()
                .all(|detail| detail.value.contains("outer_id = inner_id"))
        );
        assert!(
            !root
                .details
                .iter()
                .any(|detail| detail.value.contains("outer_id > 0"))
        );
        assert!(
            !root
                .details
                .iter()
                .any(|detail| detail.value.contains("inner_id < 5"))
        );
        let outer = plan
            .nodes
            .iter()
            .find(|node| node.relation.as_deref() == Some("outer_t"))
            .unwrap();
        assert!(
            outer
                .details
                .iter()
                .any(|detail| detail.value.contains("outer_id > 0"))
        );
        let inner = plan
            .nodes
            .iter()
            .find(|node| node.relation.as_deref() == Some("inner_t"))
            .unwrap();
        assert!(
            inner
                .details
                .iter()
                .any(|detail| detail.value.contains("inner_id < 5"))
        );
    }

    #[test]
    fn multi_document_plans_and_no_query_plan_fallback() {
        let first = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT 1" StatementSubTreeCost="0.5">
            <QueryPlan><RelOp PhysicalOp="Constant Scan" EstimateRows="1" EstimatedTotalSubtreeCost="0.5" /></QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let second = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT 2" StatementSubTreeCost="0.75">
            <QueryPlan><RelOp PhysicalOp="Result" EstimateRows="1" EstimatedTotalSubtreeCost="0.75" /></QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplans(&[first.to_string(), second.to_string()]).unwrap();
        assert_eq!(plan.roots.len(), 2);
        assert_eq!(plan.mode, ExplainMode::Estimated);
        assert_eq!(plan.total_cost, Some(1.25));
        assert_eq!(plan.nodes.len(), 4);
        assert!(plan.raw_plan.contains("SELECT 1"));
        assert!(plan.raw_plan.contains("SELECT 2"));

        let no_plan = parse_mssql_showplan("<ShowPlanXML><BatchSequence/></ShowPlanXML>").unwrap();
        assert!(no_plan.nodes.is_empty());
        assert_eq!(
            no_plan.parse_error.as_deref(),
            Some("No query plan for this statement")
        );
        assert!(no_plan.missing_indexes.is_empty());
    }

    #[test]
    fn spills_and_missing_indexes_are_parsed_sorted_and_deduplicated() {
        let xml = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT * FROM dbo.Orders o JOIN dbo.Customers c ON o.CustomerID = c.CustomerID" StatementSubTreeCost="100">
            <QueryPlan>
              <MissingIndexes>
                <MissingIndexGroup Impact="40.5">
                  <MissingIndex Database="[SalesDb]" Schema="[dbo]" Table="[Orders]]Archive]">
                    <ColumnGroup Usage="EQUALITY">
                      <Column Name="[CustomerID]" />
                      <Column Name="[Status]]Code]" />
                    </ColumnGroup>
                    <ColumnGroup Usage="INEQUALITY">
                      <Column Name="[OrderDate]" />
                    </ColumnGroup>
                    <ColumnGroup Usage="INCLUDE">
                      <Column Name="[Total]" />
                      <Column Name="[Notes]" />
                    </ColumnGroup>
                  </MissingIndex>
                </MissingIndexGroup>
                <MissingIndexGroup Impact="99.0">
                  <MissingIndex Database="[SalesDb]" Schema="[dbo]" Table="[Orders]]Archive]">
                    <ColumnGroup Usage="EQUALITY">
                      <Column Name="[CustomerID]" />
                      <Column Name="[Status]]Code]" />
                    </ColumnGroup>
                    <ColumnGroup Usage="INEQUALITY">
                      <Column Name="[OrderDate]" />
                    </ColumnGroup>
                    <ColumnGroup Usage="INCLUDE">
                      <Column Name="[Total]" />
                      <Column Name="[Notes]" />
                    </ColumnGroup>
                  </MissingIndex>
                </MissingIndexGroup>
              </MissingIndexes>
              <RelOp PhysicalOp="Table Scan" EstimateRows="1000" EstimatedTotalSubtreeCost="100">
                <Warnings>
                  <SpillToTempDb SpillLevel="2">
                    <SortSpillDetails WritesToTempDb="35" />
                  </SpillToTempDb>
                  <ColumnsWithNoStatistics>
                    <ColumnReference Column="[CustomerID]" />
                  </ColumnsWithNoStatistics>
                </Warnings>
                <TableScan>
                  <Object Database="[SalesDb]" Schema="[dbo]" Table="[Orders]]Archive]" />
                </TableScan>
              </RelOp>
            </QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplan(xml).unwrap();
        assert_eq!(plan.missing_indexes.len(), 1);
        let index = &plan.missing_indexes[0];
        assert_eq!(index.impact_pct, 99.0);
        assert_eq!(index.database.as_deref(), Some("SalesDb"));
        assert_eq!(index.table, "Orders]Archive");
        assert_eq!(index.equality, vec!["CustomerID", "Status]Code"]);
        assert_eq!(index.inequality, vec!["OrderDate"]);
        assert_eq!(index.include, vec!["Total", "Notes"]);
        assert!(index.create_sql.starts_with("CREATE NONCLUSTERED INDEX [IX_Orders]]Archive_CustomerID_Status]]Code_OrderDate] ON [dbo].[Orders]]Archive]"));
        assert!(index.create_sql.contains("INCLUDE ([Total], [Notes])"));
        assert!(index.create_sql.ends_with(';'));

        let operator = plan
            .nodes
            .iter()
            .find(|node| node.operator == "Table Scan")
            .unwrap();
        assert_eq!(operator.relation.as_deref(), Some("Orders]Archive"));
        assert!(
            operator
                .warnings
                .iter()
                .filter(|warning| warning.kind == WarningKind::Spill)
                .count()
                == 1
        );
        assert!(
            operator
                .warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::MissingStatistics)
        );
    }

    #[test]
    fn missing_index_name_is_truncated_to_128_chars() {
        let long_table = "T".repeat(140);
        let xml = format!(
            r#"<ShowPlanXML><BatchSequence><Batch><Statements>
              <StmtSimple StatementText="SELECT 1" StatementSubTreeCost="1">
                <QueryPlan>
                  <MissingIndexes><MissingIndexGroup Impact="50">
                    <MissingIndex Schema="dbo" Table="[{long_table}]">
                      <ColumnGroup Usage="EQUALITY"><Column Name="[Id]" /></ColumnGroup>
                    </MissingIndex>
                  </MissingIndexGroup></MissingIndexes>
                  <RelOp PhysicalOp="Result" EstimateRows="1" EstimatedTotalSubtreeCost="1" />
                </QueryPlan>
              </StmtSimple>
            </Statements></Batch></BatchSequence></ShowPlanXML>"#
        );
        let plan = parse_mssql_showplan(&xml).unwrap();
        assert_eq!(plan.missing_indexes.len(), 1);
        let name_start = plan.missing_indexes[0].create_sql.find("[IX_").unwrap() + 1;
        let name_end = statement_index_name_end(&plan.missing_indexes[0].create_sql, name_start);
        let name = &plan.missing_indexes[0].create_sql[name_start..name_end];
        // `]]` escaping makes the raw bracketed name longer, but the unescaped identifier is 128.
        let unescaped = name.replace("]]", "]");
        assert_eq!(unescaped.len(), 128);
    }

    fn statement_index_name_end(sql: &str, start: usize) -> usize {
        let bytes = sql.as_bytes();
        let mut index = start;
        while index < bytes.len() {
            if bytes[index] == b']' {
                if index + 1 < bytes.len() && bytes[index + 1] == b']' {
                    index += 2;
                    continue;
                }
                return index;
            }
            index += 1;
        }
        sql.len()
    }

    #[test]
    fn estimate_total_serial_uses_actual_executions() {
        let xml = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT 1" StatementSubTreeCost="1">
            <QueryPlan>
              <RelOp PhysicalOp="Index Seek" EstimateRows="10" EstimateRebinds="5" EstimateRewinds="2" EstimatedTotalSubtreeCost="1" Parallel="0">
                <RunTimeInformation>
                  <RunTimeCountersPerThread Thread="0" ActualRows="20" ActualExecutions="3" />
                </RunTimeInformation>
              </RelOp>
            </QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplan(xml).unwrap();
        let operator = &plan.nodes[1];
        assert_eq!(operator.rows.estimated_total, 30.0);
        assert_eq!(operator.rows.actual_total, Some(20.0));
        assert_eq!(operator.rows.loops, Some(3.0));
        // Older servers without ActualElapsedms fall back to cost percentages.
        assert!(operator.time.is_none());
        assert_eq!(operator.cost.pct, 100.0);
    }

    #[test]
    fn execution_ms_sums_query_time_stats_across_statements() {
        let xml = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT 1" StatementSubTreeCost="1">
            <QueryPlan>
              <QueryTimeStats CpuTime="10" ElapsedTime="12.5" />
              <RelOp PhysicalOp="Result" EstimateRows="1" EstimatedTotalSubtreeCost="1" />
            </QueryPlan>
          </StmtSimple>
          <StmtSimple StatementText="SELECT 2" StatementSubTreeCost="2">
            <QueryPlan>
              <QueryTimeStats CpuTime="5" ElapsedTime="7.5" />
              <RelOp PhysicalOp="Result" EstimateRows="1" EstimatedTotalSubtreeCost="2" />
            </QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplan(xml).unwrap();
        assert_eq!(plan.execution_ms, Some(20.0));

        let without = parse_mssql_showplan(
            r#"<ShowPlanXML><BatchSequence><Batch><Statements>
              <StmtSimple StatementText="SELECT 1" StatementSubTreeCost="1">
                <QueryPlan><RelOp PhysicalOp="Result" EstimateRows="1" EstimatedTotalSubtreeCost="1" /></QueryPlan>
              </StmtSimple>
            </Statements></Batch></BatchSequence></ShowPlanXML>"#,
        )
        .unwrap();
        assert_eq!(without.execution_ms, None);
    }

    #[test]
    fn actual_scan_rows_read_populates_scanned_and_warns_large_scan() {
        let xml = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT * FROM dbo.Big" StatementSubTreeCost="100">
            <QueryPlan>
              <RelOp PhysicalOp="Table Scan" EstimateRows="5" EstimateRebinds="0" EstimateRewinds="0" EstimatedTotalSubtreeCost="100" Parallel="0">
                <RunTimeInformation>
                  <RunTimeCountersPerThread Thread="0" ActualRows="3" ActualRowsRead="60000" ActualExecutions="1" ActualElapsedms="50" ActualExecutionMode="Row" />
                  <RunTimeCountersPerThread Thread="1" ActualRows="2" ActualRowsRead="40000" ActualExecutions="1" ActualElapsedms="40" ActualExecutionMode="Row" />
                </RunTimeInformation>
                <TableScan>
                  <Object Schema="dbo" Table="Big" />
                </TableScan>
              </RelOp>
            </QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplan(xml).unwrap();
        let scan = plan
            .nodes
            .iter()
            .find(|node| node.operator == "Table Scan")
            .unwrap();
        assert_eq!(scan.rows.actual_total, Some(5.0));
        assert_eq!(scan.rows.scanned, Some(100_000.0));
        assert!(
            scan.warnings
                .iter()
                .any(|warning| warning.kind == WarningKind::LargeScan)
        );
    }

    #[test]
    fn estimated_scan_rows_read_populates_scanned() {
        let xml = r#"<ShowPlanXML><BatchSequence><Batch><Statements>
          <StmtSimple StatementText="SELECT * FROM dbo.Big" StatementSubTreeCost="100">
            <QueryPlan>
              <RelOp PhysicalOp="Clustered Index Scan" EstimateRows="5" EstimatedRowsRead="100000" EstimateRebinds="0" EstimateRewinds="0" EstimatedTotalSubtreeCost="100" Parallel="0">
                <IndexScan>
                  <Object Schema="dbo" Table="Big" Index="IX_Big" />
                </IndexScan>
              </RelOp>
            </QueryPlan>
          </StmtSimple>
        </Statements></Batch></BatchSequence></ShowPlanXML>"#;
        let plan = parse_mssql_showplan(xml).unwrap();
        assert_eq!(plan.mode, ExplainMode::Estimated);
        let scan = plan
            .nodes
            .iter()
            .find(|node| node.operator == "Clustered Index Scan")
            .unwrap();
        assert_eq!(scan.rows.scanned, Some(100_000.0));
    }

    #[test]
    fn invalid_xml_returns_error() {
        assert!(parse_mssql_showplan("<ShowPlanXML><Broken>").is_err());
    }
}
