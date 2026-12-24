//! Visual SQL execution plan model and parsers.
//!
//! The module parses PostgreSQL `EXPLAIN (FORMAT JSON)` output and SQL Server Showplan XML
//! into one dialect-neutral tree, then annotates it with heuristics such as row misestimates,
//! large scans and key lookups. All parsing and analysis is read-only and must never panic on
//! server supplied input.

use std::time::Duration;

use crate::provider::CancellationToken;
use crate::sql_guard::Dialect;

pub mod analyze;
pub mod mssql;
pub mod postgres;

pub use analyze::analyze_plan;
pub use mssql::{parse_mssql_showplan, parse_mssql_showplans};
pub use postgres::parse_postgres_plan;

/// Whether the plan only contains optimizer estimates or also runtime measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExplainMode {
    /// Optimizer estimate only (does not execute the statement).
    Estimated,
    /// Executes the statement and captures runtime counters.
    Actual,
}

/// Wire format of the raw server plan text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlanFormat {
    /// PostgreSQL JSON.
    Json,
    /// SQL Server Showplan XML.
    Xml,
}

/// Request passed to [`crate::provider::SqlProvider::explain`].
#[derive(Debug, Clone)]
pub struct ExplainRequest {
    /// SQL statement to explain (without a leading `EXPLAIN` / `SET SHOWPLAN_*`).
    pub sql: String,
    /// Estimated or actual execution plan.
    pub mode: ExplainMode,
    /// Optional deadline for the explain round-trip.
    pub timeout: Option<Duration>,
    /// Token used to cancel the explain round-trip.
    pub cancel: Option<CancellationToken>,
    /// Whether the request must run read-only.
    pub read_only: bool,
}

impl ExplainRequest {
    /// Creates an explain request for `sql`.
    pub fn new(sql: impl Into<String>, mode: ExplainMode) -> Self {
        Self {
            sql: sql.into(),
            mode,
            timeout: None,
            cancel: None,
            read_only: false,
        }
    }

    /// Sets the request deadline.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Sets the cancellation token.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Sets the read-only flag.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Whether this request must run read-only, combining the connection flag with the request
    /// flag.
    pub fn effective_read_only(&self, provider_read_only: bool) -> bool {
        provider_read_only || self.read_only
    }
}

/// Index of a node in [`ExecutionPlan::nodes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u32);

/// Whether a node is a synthetic statement wrapper or an actual physical operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKind {
    /// Statement wrapper node (SQL Server `QueryPlan`).
    Statement,
    /// Physical operator node.
    Operator,
}

/// One parsed execution plan.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecutionPlan {
    /// Estimated or actual mode detected from the plan payload.
    pub mode: ExplainMode,
    /// SQL dialect the plan came from.
    pub dialect: Dialect,
    /// Flat pre-order arena: `nodes[id.0 as usize].id == id`.
    pub nodes: Vec<PlanNode>,
    /// Root nodes of the plan forest.
    pub roots: Vec<NodeId>,
    /// Total optimizer cost of the plan, when present.
    pub total_cost: Option<f64>,
    /// Execution duration in milliseconds, when reported.
    pub execution_ms: Option<f64>,
    /// Planning duration in milliseconds, when reported.
    pub planning_ms: Option<f64>,
    /// Plan-level native warnings and metadata notes.
    pub warnings: Vec<PlanWarning>,
    /// Ranked operator bottlenecks computed by [`analyze_plan`].
    pub bottlenecks: Vec<Bottleneck>,
    /// Missing index recommendations (SQL Server).
    pub missing_indexes: Vec<MissingIndex>,
    /// Exact raw server payload; never mutated.
    pub raw_plan: String,
    /// Format of [`raw_plan`](Self::raw_plan).
    pub raw_format: PlanFormat,
    /// Parse or fallback explanation when no operator tree is available.
    pub parse_error: Option<String>,
}

impl ExecutionPlan {
    /// Returns the node with `id`, when it exists.
    pub fn node(&self, id: NodeId) -> Option<&PlanNode> {
        self.nodes.get(id.0 as usize)
    }
}

/// One plan operator (or synthetic statement wrapper).
#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    /// Stable id within the plan arena.
    pub id: NodeId,
    /// Parent node, when the node is not a root.
    pub parent: Option<NodeId>,
    /// Child node ids in document order.
    pub children: Vec<NodeId>,
    /// Tree depth, starting at 0 for roots.
    pub depth: u16,
    /// Statement wrapper or physical operator.
    pub kind: NodeKind,
    /// Human-readable operator display name (for example `"Hash Join"` or `"Parallel Seq Scan"`).
    pub operator: String,
    /// Logical operator reported by SQL Server, when different from the physical operator.
    pub logical_op: Option<String>,
    /// Schema of the primary object, when known.
    pub schema: Option<String>,
    /// Table/relation of the primary object, when known.
    pub relation: Option<String>,
    /// Index of the primary object, when known.
    pub index: Option<String>,
    /// Table alias of the primary object, when known.
    pub alias: Option<String>,
    /// Whether the operator ran in parallel.
    pub parallel: bool,
    /// Cost information.
    pub cost: PlanCost,
    /// Row estimate and actual counters.
    pub rows: PlanRows,
    /// Runtime timing information (actual plans only).
    pub time: Option<PlanTime>,
    /// Exclusive I/O counters for this node, when reported.
    pub io: Option<PlanIo>,
    /// Predicate, key, output and other operator details.
    pub details: Vec<PlanDetail>,
    /// Warnings attached to this node (native and analyzer heuristics).
    pub warnings: Vec<PlanWarning>,
}

/// Cost metrics for a node.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlanCost {
    /// Startup cost, when reported.
    pub startup: Option<f64>,
    /// Inclusive total cost, when reported.
    pub total: Option<f64>,
    /// Cost exclusive of child operators, when derivable.
    pub exclusive: Option<f64>,
    /// Share of the plan's selected cost/time metric, in percent.
    pub pct: f32,
}

/// Row estimate and actual execution counters.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlanRows {
    /// Estimated rows per loop.
    pub estimated: f64,
    /// Estimated rows across all loops (or rebinds/rewinds).
    pub estimated_total: f64,
    /// Actual rows across all loops and threads, when measured.
    pub actual_total: Option<f64>,
    /// Number of loops/executions, when measured.
    pub loops: Option<f64>,
    /// Rows scanned including rows removed by a filter, when derivable.
    pub scanned: Option<f64>,
    /// Rows removed by a filter/recheck per loop, when reported.
    pub removed_by_filter: Option<f64>,
}

/// Runtime timing information for a node.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanTime {
    /// Inclusive elapsed time in milliseconds.
    pub total_ms: f64,
    /// Exclusive elapsed time in milliseconds.
    pub exclusive_ms: f64,
    /// Share of the plan's selected time metric, in percent.
    pub pct: f32,
}

/// Exclusive I/O counters for a node.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlanIo {
    /// Buffer/cache hits.
    pub hit: Option<u64>,
    /// Physical reads.
    pub read: Option<u64>,
    /// Pages dirtied.
    pub dirtied: Option<u64>,
    /// Pages written.
    pub written: Option<u64>,
    /// Temporary blocks read.
    pub temp_read: Option<u64>,
    /// Temporary blocks written.
    pub temp_written: Option<u64>,
}

/// Kind of an operator detail line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetailKind {
    /// Filter predicate.
    Filter,
    /// Index condition/predicate.
    IndexCond,
    /// Join condition/predicate.
    JoinCond,
    /// Sort key columns.
    SortKey,
    /// Grouping key columns.
    GroupKey,
    /// Output column list.
    Output,
    /// Any other detail.
    Other,
}

/// One detail line attached to a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanDetail {
    /// Semantic kind of the detail.
    pub kind: DetailKind,
    /// Short label (for example `"Filter"` or `"Sort Key"`).
    pub label: String,
    /// Detail value.
    pub value: String,
}

impl PlanDetail {
    /// Creates a detail line.
    pub fn new(kind: DetailKind, label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            kind,
            label: label.into(),
            value: value.into(),
        }
    }
}

/// Severity of a warning or bottleneck.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    /// Informational note.
    Info,
    /// Warning that may explain slowness.
    Warning,
    /// Critical problem (for example a very large misestimate or seek-affecting conversion).
    Critical,
}

/// Kind of a plan warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WarningKind {
    /// Sort/hash/exchange spilled to tempdb or disk.
    Spill,
    /// Implicit or plan-affecting conversion.
    ImplicitConversion,
    /// Join without a join predicate.
    NoJoinPredicate,
    /// Missing column statistics.
    MissingStatistics,
    /// Analyzer: estimated vs actual row count misestimate.
    RowMisestimate,
    /// Analyzer: large sequential/table/clustered-index scan.
    LargeScan,
    /// Analyzer: hot key/RID lookup.
    KeyLookup,
    /// Memory grant problem.
    MemoryGrant,
    /// JIT compilation was used.
    Jit,
    /// Triggers fired or are present.
    Triggers,
    /// Other warning.
    Other,
}

/// One warning attached to a plan or node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWarning {
    /// Warning category.
    pub kind: WarningKind,
    /// Warning severity.
    pub severity: Severity,
    /// Human-readable message.
    pub message: String,
}

impl PlanWarning {
    /// Creates a warning.
    pub fn new(kind: WarningKind, severity: Severity, message: impl Into<String>) -> Self {
        Self {
            kind,
            severity,
            message: message.into(),
        }
    }
}

/// One ranked bottleneck operator.
#[derive(Debug, Clone, PartialEq)]
pub struct Bottleneck {
    /// Operator node id.
    pub node_id: NodeId,
    /// Short display title.
    pub title: String,
    /// Why the node is considered a bottleneck.
    pub reason: String,
    /// Selected cost/time share in percent.
    pub pct: f32,
    /// Highest severity associated with the node.
    pub severity: Severity,
}

/// One SQL Server missing index recommendation.
#[derive(Debug, Clone, PartialEq)]
pub struct MissingIndex {
    /// Estimated impact percentage reported by SQL Server.
    pub impact_pct: f64,
    /// Database name, when reported.
    pub database: Option<String>,
    /// Schema name, when reported.
    pub schema: Option<String>,
    /// Table name (unquoted).
    pub table: String,
    /// Equality key columns (unquoted).
    pub equality: Vec<String>,
    /// Inequality key columns (unquoted).
    pub inequality: Vec<String>,
    /// Included columns (unquoted).
    pub include: Vec<String>,
    /// Ready-to-copy `CREATE NONCLUSTERED INDEX` statement.
    pub create_sql: String,
}

/// Builds an `ExecutionPlan` that preserves only the raw server text and an explanation.
pub fn raw_only_plan(
    raw: String,
    fmt: PlanFormat,
    dialect: Dialect,
    mode: ExplainMode,
    err: String,
) -> ExecutionPlan {
    ExecutionPlan {
        mode,
        dialect,
        nodes: Vec::new(),
        roots: Vec::new(),
        total_cost: None,
        execution_ms: None,
        planning_ms: None,
        warnings: Vec::new(),
        bottlenecks: Vec::new(),
        missing_indexes: Vec::new(),
        raw_plan: raw,
        raw_format: fmt,
        parse_error: Some(err),
    }
}

/// Returns a display-friendly version of [`ExecutionPlan::raw_plan`].
///
/// JSON is pretty-printed and XML is indented. If the raw payload cannot be formatted it is
/// returned unchanged. Copy actions should use [`ExecutionPlan::raw_plan`] verbatim instead.
pub fn pretty_raw(plan: &ExecutionPlan) -> String {
    match plan.raw_format {
        PlanFormat::Json => serde_json::from_str::<serde_json::Value>(&plan.raw_plan)
            .ok()
            .and_then(|value| serde_json::to_string_pretty(&value).ok())
            .unwrap_or_else(|| plan.raw_plan.clone()),
        PlanFormat::Xml => pretty_xml(&plan.raw_plan),
    }
}

/// Indents a raw XML document for display without changing its tokens or values.
fn pretty_xml(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len() + xml.len() / 4);
    let mut indent = 0usize;
    let mut cursor = 0usize;

    while cursor < xml.len() {
        let Some(rel_start) = xml[cursor..].find('<') else {
            let text = &xml[cursor..];
            push_xml_text(&mut out, text, indent);
            break;
        };
        let start = cursor + rel_start;
        if start > cursor {
            push_xml_text(&mut out, &xml[cursor..start], indent);
        }

        let rest = &xml[start..];
        let end = if rest.starts_with("<!--") {
            rest.find("-->").map(|pos| pos + 3)
        } else if rest.starts_with("<![CDATA[") {
            rest.find("]]>").map(|pos| pos + 3)
        } else if rest.starts_with("<?") {
            rest.find("?>").map(|pos| pos + 2)
        } else {
            find_tag_end(rest)
        };
        let Some(end) = end else {
            push_xml_text(&mut out, rest, indent);
            break;
        };

        let token = &xml[start..start + end];
        cursor = start + end;

        let is_comment =
            token.starts_with("<!--") || token.starts_with("<![CDATA[") || token.starts_with("<?");
        let is_closing = !is_comment && token.starts_with("</");
        let is_self_closing = !is_comment && token.ends_with("/>");

        if is_closing {
            indent = indent.saturating_sub(1);
        }
        if !token.trim().is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            for _ in 0..indent {
                out.push_str("  ");
            }
            out.push_str(token.trim());
        }
        if !is_comment && !is_closing && !is_self_closing && token.starts_with('<') {
            indent += 1;
        }
    }

    out
}

/// Finds the closing `>` of an XML tag while respecting quoted attributes.
fn find_tag_end(rest: &str) -> Option<usize> {
    let mut quote = None;
    for (index, ch) in rest.char_indices() {
        match quote {
            Some(active) => {
                if ch == active {
                    quote = None;
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                '>' => return Some(index + ch.len_utf8()),
                _ => {}
            },
        }
    }
    None
}

fn push_xml_text(out: &mut String, text: &str, indent: usize) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    for _ in 0..indent {
        out.push_str("  ");
    }
    out.push_str(trimmed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_only_plan_preserves_raw_text() {
        let plan = raw_only_plan(
            "SELECT 1".to_string(),
            PlanFormat::Json,
            Dialect::Postgres,
            ExplainMode::Estimated,
            "No query plan for this statement".to_string(),
        );
        assert_eq!(plan.raw_plan, "SELECT 1");
        assert_eq!(plan.raw_format, PlanFormat::Json);
        assert_eq!(plan.dialect, Dialect::Postgres);
        assert_eq!(
            plan.parse_error.as_deref(),
            Some("No query plan for this statement")
        );
        assert!(plan.nodes.is_empty());
        assert!(plan.roots.is_empty());
    }

    #[test]
    fn pretty_raw_pretty_prints_json_and_falls_back() {
        let mut plan = raw_only_plan(
            r#"{"Plan":{"Node Type":"Seq Scan"}}"#.to_string(),
            PlanFormat::Json,
            Dialect::Postgres,
            ExplainMode::Estimated,
            String::new(),
        );
        let pretty = pretty_raw(&plan);
        assert!(pretty.contains('\n'));
        assert!(pretty.contains("\"Plan\""));

        plan.raw_plan = "not json".to_string();
        assert_eq!(pretty_raw(&plan), "not json");
    }

    #[test]
    fn pretty_raw_indents_xml() {
        let plan = raw_only_plan(
            "<ShowPlanXML><BatchSequence><Batch/></BatchSequence></ShowPlanXML>".to_string(),
            PlanFormat::Xml,
            Dialect::TSql,
            ExplainMode::Estimated,
            String::new(),
        );
        let pretty = pretty_raw(&plan);
        assert_eq!(
            pretty,
            "<ShowPlanXML>\n  <BatchSequence>\n    <Batch/>\n  </BatchSequence>\n</ShowPlanXML>"
        );
    }

    #[test]
    fn explain_request_builder_sets_options() {
        let token = CancellationToken::new();
        let request = ExplainRequest::new("SELECT 1", ExplainMode::Actual)
            .with_timeout(Duration::from_secs(3))
            .with_cancel(token)
            .with_read_only(true);
        assert_eq!(request.sql, "SELECT 1");
        assert_eq!(request.mode, ExplainMode::Actual);
        assert_eq!(request.timeout, Some(Duration::from_secs(3)));
        assert!(request.cancel.is_some());
        assert!(request.read_only);
        assert!(request.effective_read_only(false));
        assert!(request.effective_read_only(true));
    }
}
