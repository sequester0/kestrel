//! Compact, token-efficient renderers for tool evidence.

use kestrel_core::{
    CellValue, Dialect, ExecutionPlan, ExplainMode, NodeKind, ObjectDetails, TabularResult,
};

use crate::redact;

const MAX_TABLE_ROWS: usize = 20;
const MAX_CELL_CHARS: usize = 200;
const REDACTED_CELL: &str = "[REDACTED]";
const SENSITIVE_COLUMN_PATTERNS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "private_key",
    "credential",
    "hash",
    "salt",
];

/// Caps `input` to at most `max_bytes` UTF-8 bytes, appending a truncation marker when cut.
pub(crate) fn cap_bytes(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    const MARKER: &str = "\n… (truncated)";
    if max_bytes <= MARKER.len() {
        let mut cut = max_bytes.min(input.len());
        while cut > 0 && !input.is_char_boundary(cut) {
            cut -= 1;
        }
        return (input[..cut].to_string(), true);
    }
    let mut cut = max_bytes - MARKER.len();
    while cut > 0 && !input.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut out = String::with_capacity(cut + MARKER.len());
    out.push_str(&input[..cut]);
    out.push_str(MARKER);
    (out, true)
}

/// Caps `input` to at most `max_bytes` UTF-8 bytes, keeping the **tail** (newest lines) and
/// prefixing a marker when earlier content is dropped.
pub(crate) fn cap_bytes_tail(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_string(), false);
    }
    const MARKER: &str = "… (earlier lines truncated)\n";
    if max_bytes <= MARKER.len() {
        let mut start = input.len().saturating_sub(max_bytes);
        while start < input.len() && !input.is_char_boundary(start) {
            start += 1;
        }
        return (input[start..].to_string(), true);
    }
    let budget = max_bytes - MARKER.len();
    let mut start = input.len() - budget;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    let mut out = String::with_capacity(MARKER.len() + input.len() - start);
    out.push_str(MARKER);
    out.push_str(&input[start..]);
    (out, true)
}

fn qualified_object(schema: &str, name: &str) -> String {
    if schema.trim().is_empty() {
        name.to_string()
    } else {
        format!("{schema}.{name}")
    }
}

/// Renders [`ObjectDetails`] in a compact DDL-like form.
pub(crate) fn render_object_details(details: &ObjectDetails) -> String {
    let mut out = String::new();
    out.push_str(&qualified_object(&details.schema, &details.name));
    out.push_str(" (");
    out.push_str(&details.kind);
    if let Some(rows) = details.row_estimate {
        out.push_str(&format!(", rows~{rows}"));
    }
    out.push_str(")\n");

    for column in &details.columns {
        out.push_str("  ");
        out.push_str(&column.name);
        out.push(' ');
        out.push_str(&column.sql_type);
        if column.is_pk {
            out.push_str(" PK");
        }
        if column.identity {
            out.push_str(" IDENTITY");
        }
        out.push_str(if column.nullable {
            " NULL"
        } else {
            " NOT NULL"
        });
        if let Some(default) = column.default.as_deref() {
            let default = default.trim();
            if !default.is_empty() {
                out.push_str(" DEFAULT ");
                out.push_str(default);
            }
        }
        out.push('\n');
    }

    if !details.indexes.is_empty() {
        out.push_str("indexes:\n");
        for index in &details.indexes {
            out.push_str("  ");
            if index.primary {
                out.push_str("PK ");
            } else if index.unique {
                out.push_str("UNIQUE ");
            }
            out.push_str(&index.name);
            out.push('(');
            out.push_str(&index.columns.join(", "));
            out.push(')');
            if !index.included.is_empty() {
                out.push_str(" INCLUDE (");
                out.push_str(&index.included.join(", "));
                out.push(')');
            }
            out.push('\n');
        }
    }

    if !details.foreign_keys.is_empty() {
        out.push_str("fks:\n");
        for fk in &details.foreign_keys {
            out.push_str("  ");
            out.push_str(&fk.name);
            out.push_str(" (");
            out.push_str(&fk.columns.join(", "));
            out.push_str(") -> ");
            out.push_str(&qualified_object(&fk.ref_schema, &fk.ref_table));
            out.push('(');
            out.push_str(&fk.ref_columns.join(", "));
            out.push_str(")\n");
        }
    }

    if !details.referenced_by.is_empty() {
        out.push_str("referenced_by:\n");
        for fk in &details.referenced_by {
            out.push_str("  ");
            out.push_str(&qualified_object(&fk.schema, &fk.table));
            out.push('(');
            out.push_str(&fk.columns.join(", "));
            out.push_str(") -> ");
            out.push_str(&fk.name);
            out.push('\n');
        }
    }

    out.trim_end().to_string()
}

fn is_sensitive_column(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_COLUMN_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
        || redact::is_sensitive_name(name)
}

fn raw_cell(cell: &CellValue) -> String {
    match cell {
        CellValue::Bytes(bytes) => format!("<{} bytes>", bytes.len()),
        CellValue::Null => "NULL".to_string(),
        other => other.to_string(),
    }
}

fn render_cell(cell: &CellValue, sensitive: bool) -> String {
    if sensitive {
        return REDACTED_CELL.to_string();
    }
    let raw = redact::redact_secrets(&raw_cell(cell));
    let single_line = raw.replace(['\r', '\n'], " ");
    if single_line.chars().count() <= MAX_CELL_CHARS {
        single_line
    } else {
        let mut truncated: String = single_line.chars().take(MAX_CELL_CHARS - 1).collect();
        truncated.push('…');
        truncated
    }
}

fn render_cell_truncated(cell: &CellValue, sensitive: bool) -> bool {
    if sensitive {
        return false;
    }
    let raw = redact::redact_secrets(&raw_cell(cell));
    raw.chars().count() > MAX_CELL_CHARS || raw.contains(['\r', '\n'])
}

/// Renders a [`TabularResult`] as a compact pipe-delimited table capped to 20 rows, 200 chars
/// per cell and `max_bytes` total bytes.
pub(crate) fn render_tabular(result: &TabularResult, max_bytes: usize) -> (String, bool) {
    let mut out = String::new();
    let mut truncated = result.truncated;

    if result.columns.is_empty() {
        if let Some(affected) = result.rows_affected {
            out.push_str(&format!("rows affected: {affected}"));
        } else {
            out.push_str("(no rows)");
        }
        let (capped, capped_truncated) = cap_bytes(&out, max_bytes);
        return (capped, truncated || capped_truncated);
    }

    let headers = result
        .columns
        .iter()
        .map(|column| column.name.replace(['\r', '\n'], " "))
        .collect::<Vec<_>>();
    out.push_str(&headers.join(" | "));

    let sensitive_columns = result
        .columns
        .iter()
        .map(|column| is_sensitive_column(&column.name))
        .collect::<Vec<_>>();
    let total_rows = result.rows.len();
    let shown_rows = total_rows.min(MAX_TABLE_ROWS);
    for row in result.rows.iter().take(MAX_TABLE_ROWS) {
        out.push('\n');
        let cells = (0..result.columns.len())
            .map(|index| {
                let sensitive = sensitive_columns.get(index).copied().unwrap_or(false);
                row.get(index)
                    .map(|cell| render_cell(cell, sensitive))
                    .unwrap_or_else(|| "".to_string())
            })
            .collect::<Vec<_>>();
        out.push_str(&cells.join(" | "));
    }
    if result.rows.iter().take(MAX_TABLE_ROWS).any(|row| {
        row.iter().enumerate().any(|(column_index, cell)| {
            render_cell_truncated(
                cell,
                sensitive_columns
                    .get(column_index)
                    .copied()
                    .unwrap_or(false),
            )
        })
    }) {
        truncated = true;
    }
    if total_rows > MAX_TABLE_ROWS {
        out.push_str(&format!("\n… showing {shown_rows} of {total_rows} rows"));
    } else if result.truncated {
        out.push_str("\n… more rows exist on the server");
    }
    if result.rows.is_empty() && result.rows_affected.is_some() {
        out.push_str(&format!(
            "\nrows affected: {}",
            result.rows_affected.unwrap_or_default()
        ));
    }

    let (capped, capped_truncated) = cap_bytes(&out, max_bytes);
    (capped, truncated || capped_truncated)
}

fn explain_mode_label(mode: ExplainMode) -> &'static str {
    match mode {
        ExplainMode::Estimated => "estimated",
        ExplainMode::Actual => "actual",
    }
}

fn dialect_label(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => "postgresql",
        Dialect::TSql => "tsql",
        Dialect::MySql => "mysql",
        Dialect::ClickHouse => "clickhouse",
    }
}

/// Renders a compact text summary of an [`ExecutionPlan`].
pub(crate) fn render_plan(plan: &ExecutionPlan) -> String {
    let mut out = format!(
        "{} {} plan: {} nodes",
        explain_mode_label(plan.mode),
        dialect_label(plan.dialect),
        plan.nodes.len()
    );
    if let Some(cost) = plan.total_cost {
        out.push_str(&format!(", total_cost={cost:.2}"));
    }
    out.push('\n');

    for node in &plan.nodes {
        if node.kind == NodeKind::Statement && node.children.is_empty() && node.operator.is_empty()
        {
            continue;
        }
        let indent = "  ".repeat(node.depth as usize);
        out.push_str(&indent);
        out.push_str("- ");
        out.push_str(&node.operator);
        if let Some(relation) = node.relation.as_deref() {
            out.push_str(" on ");
            if let Some(schema) = node.schema.as_deref() {
                out.push_str(schema);
                out.push('.');
            }
            out.push_str(relation);
        }
        if let Some(index) = node.index.as_deref() {
            out.push_str(&format!(" index={index}"));
        }
        if node.rows.estimated_total > 0.0 {
            out.push_str(&format!(" est_rows={:.0}", node.rows.estimated_total));
        }
        if node.cost.pct > 0.0 {
            out.push_str(&format!(" cost={:.0}%", node.cost.pct));
        }
        if let Some(warning) = node.warnings.first() {
            out.push_str(&format!(
                " warning=\"{}\"",
                warning.message.replace('\n', " ")
            ));
        }
        out.push('\n');
    }

    if let Some(parse_error) = plan.parse_error.as_deref() {
        out.push_str(&format!("plan parse fallback: {parse_error}\n"));
    }
    if !plan.bottlenecks.is_empty() {
        out.push_str("bottlenecks:\n");
        for bottleneck in plan.bottlenecks.iter().take(5) {
            out.push_str(&format!(
                "  - {} ({:.0}%): {}\n",
                bottleneck.title, bottleneck.pct, bottleneck.reason
            ));
        }
    }
    if !plan.missing_indexes.is_empty() {
        out.push_str("missing indexes:\n");
        for index in plan.missing_indexes.iter().take(3) {
            out.push_str(&format!(
                "  - {}.{} (impact {:.0}%)\n",
                index.schema.as_deref().unwrap_or(""),
                index.table,
                index.impact_pct
            ));
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{
        ColumnMeta, ForeignKey, ObjectColumn, ObjectIndex, PlanCost, PlanNode, PlanRows,
    };

    #[test]
    fn cap_bytes_tail_preserves_newest_lines_on_utf8_boundaries() {
        let text = "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8";
        let (capped, truncated) = cap_bytes_tail(text, 50);
        assert!(truncated);
        assert!(capped.len() <= 50, "{} bytes", capped.len());
        assert!(
            capped.starts_with("… (earlier lines truncated)\n"),
            "{capped}"
        );
        assert!(capped.ends_with("line 8"), "{capped}");
        assert!(capped.contains("line 6"), "{capped}");
        assert!(!capped.contains("line 1"), "{capped}");

        // The cut happens on a valid UTF-8 boundary even with multi-byte characters.
        let unicode = "öööööööööö-old tail line\nfinal line";
        let (capped, truncated) = cap_bytes_tail(unicode, 44);
        assert!(truncated);
        assert!(capped.len() <= 44, "{} bytes", capped.len());
        assert!(capped.ends_with("final line"), "{capped}");
        assert!(unicode.ends_with(capped.trim_start_matches("… (earlier lines truncated)\n")));

        // Tiny budgets strip the marker but still keep a valid suffix within budget.
        let (capped, truncated) = cap_bytes_tail(unicode, 12);
        assert!(truncated);
        assert!(capped.len() <= 12);
        assert!(capped.ends_with("line"), "{capped}");

        // Input that already fits is returned untouched.
        let (unchanged, truncated) = cap_bytes_tail("short", 32);
        assert!(!truncated);
        assert_eq!(unchanged, "short");
    }

    #[test]
    fn renders_object_details_compactly() {
        let details = ObjectDetails {
            schema: "public".to_string(),
            name: "characters".to_string(),
            kind: "table".to_string(),
            columns: vec![
                ObjectColumn {
                    name: "id".to_string(),
                    sql_type: "integer".to_string(),
                    nullable: false,
                    default: Some("nextval('characters_id_seq')".to_string()),
                    identity: false,
                    is_pk: true,
                },
                ObjectColumn {
                    name: "team_id".to_string(),
                    sql_type: "integer".to_string(),
                    nullable: true,
                    default: None,
                    identity: false,
                    is_pk: false,
                },
            ],
            indexes: vec![ObjectIndex {
                name: "characters_pkey".to_string(),
                unique: true,
                primary: true,
                columns: vec!["id".to_string()],
                included: vec![],
            }],
            foreign_keys: vec![ForeignKey {
                name: "characters_team_fk".to_string(),
                schema: "public".to_string(),
                table: "characters".to_string(),
                columns: vec!["team_id".to_string()],
                ref_schema: "public".to_string(),
                ref_table: "teams".to_string(),
                ref_columns: vec!["id".to_string()],
            }],
            referenced_by: vec![ForeignKey {
                name: "members_character_fk".to_string(),
                schema: "public".to_string(),
                table: "members".to_string(),
                columns: vec!["character_id".to_string()],
                ref_schema: "public".to_string(),
                ref_table: "characters".to_string(),
                ref_columns: vec!["id".to_string()],
            }],
            row_estimate: Some(1234),
            triggers: Vec::new(),
        };
        let rendered = render_object_details(&details);
        assert!(rendered.contains("public.characters (table, rows~1234)"));
        assert!(rendered.contains("id integer PK NOT NULL DEFAULT nextval('characters_id_seq')"));
        assert!(rendered.contains("team_id integer NULL"));
        assert!(rendered.contains("PK characters_pkey(id)"));
        assert!(rendered.contains("characters_team_fk (team_id) -> public.teams(id)"));
        assert!(rendered.contains("public.members(character_id) -> members_character_fk"));
    }

    #[test]
    fn renders_table_with_limits_and_binary_cells() {
        let result = TabularResult::new(
            vec![
                ColumnMeta::new("id"),
                ColumnMeta::new("blob"),
                ColumnMeta::new("text"),
            ],
            (0..25)
                .map(|i| {
                    vec![
                        CellValue::Int(i),
                        CellValue::Bytes(vec![1, 2, 3].into()),
                        CellValue::text("x".repeat(250)),
                    ]
                })
                .collect(),
        );
        let (rendered, truncated) = render_tabular(&result, 64 * 1024);
        assert!(truncated);
        assert!(rendered.contains("<3 bytes>"));
        assert!(rendered.contains("showing 20 of 25 rows"));
        assert_eq!(rendered.lines().count(), 22);
        assert!(rendered.len() <= 64 * 1024);
        for line in rendered.lines().skip(1).take(20) {
            let cell = line.split(" | ").nth(2).unwrap();
            assert!(cell.chars().count() <= 200);
        }
    }

    #[test]
    fn masks_sensitive_columns_and_redacts_before_truncating() {
        let long_jwt = format!(
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.{}",
            "a".repeat(250)
        );
        let result = TabularResult::new(
            vec![
                ColumnMeta::new("user_name"),
                ColumnMeta::new("password_hash"),
                ColumnMeta::new("api_key"),
                ColumnMeta::new("payload"),
            ],
            vec![vec![
                CellValue::text("alice"),
                CellValue::text("hash-value"),
                CellValue::text("secret-key-value"),
                CellValue::text(format!("token {long_jwt}")),
            ]],
        );
        let (rendered, _) = render_tabular(&result, 64 * 1024);
        assert!(rendered.contains("alice"), "{rendered}");
        assert!(!rendered.contains("hash-value"), "{rendered}");
        assert!(!rendered.contains("secret-key-value"), "{rendered}");
        assert_eq!(rendered.matches("[REDACTED]").count(), 2, "{rendered}");
        assert!(rendered.contains("[REDACTED_JWT]"), "{rendered}");
        assert!(!rendered.contains("eyJhbGciOiJIUzI1NiJ9"), "{rendered}");
    }

    #[test]
    fn masks_pii_columns_and_redacts_pii_values_in_cells() {
        let result = TabularResult::new(
            vec![
                ColumnMeta::new("email"),
                ColumnMeta::new("phoneNumber"),
                ColumnMeta::new("ip_address"),
                ColumnMeta::new("note"),
            ],
            vec![vec![
                CellValue::text("alice@example.com"),
                CellValue::text("+90 555 000 00 00"),
                CellValue::text("10.0.0.1"),
                CellValue::text("reach alice@example.com"),
            ]],
        );
        let (rendered, _) = render_tabular(&result, 64 * 1024);
        assert_eq!(rendered.matches("[REDACTED]").count(), 2, "{rendered}");
        assert!(rendered.contains("10.0.0.1"), "{rendered}");
        assert!(rendered.contains("[REDACTED_EMAIL]"), "{rendered}");
        assert!(!rendered.contains("alice@example.com"), "{rendered}");
    }

    #[test]
    fn caps_table_bytes_and_handles_empty_results() {
        let result = TabularResult::new(
            vec![ColumnMeta::new("v")],
            vec![vec![CellValue::text("z".repeat(500))]],
        );
        let (rendered, truncated) = render_tabular(&result, 64);
        assert!(truncated);
        assert!(rendered.len() <= 64);
        assert!(rendered.contains("truncated"));

        let empty = TabularResult::default();
        let (rendered, truncated) = render_tabular(&empty, 1024);
        assert_eq!(rendered, "(no rows)");
        assert!(!truncated);
    }

    #[test]
    fn renders_plan_nodes() {
        let plan = ExecutionPlan {
            mode: ExplainMode::Estimated,
            dialect: Dialect::Postgres,
            nodes: vec![PlanNode {
                id: kestrel_core::NodeId(0),
                parent: None,
                children: vec![],
                depth: 0,
                kind: NodeKind::Operator,
                operator: "Seq Scan".to_string(),
                logical_op: None,
                schema: Some("public".to_string()),
                relation: Some("players".to_string()),
                index: None,
                alias: None,
                parallel: false,
                cost: PlanCost {
                    startup: Some(0.0),
                    total: Some(10.0),
                    exclusive: Some(10.0),
                    pct: 100.0,
                },
                rows: PlanRows {
                    estimated: 10.0,
                    estimated_total: 10.0,
                    ..PlanRows::default()
                },
                time: None,
                io: None,
                details: Vec::new(),
                warnings: Vec::new(),
            }],
            roots: vec![kestrel_core::NodeId(0)],
            total_cost: Some(10.0),
            execution_ms: None,
            planning_ms: None,
            warnings: Vec::new(),
            bottlenecks: Vec::new(),
            missing_indexes: Vec::new(),
            raw_plan: "[]".to_string(),
            raw_format: kestrel_core::PlanFormat::Json,
            parse_error: None,
        };
        let rendered = render_plan(&plan);
        assert!(rendered.contains("estimated postgresql plan: 1 nodes"));
        assert!(rendered.contains("Seq Scan on public.players"));
        assert!(rendered.contains("est_rows=10"));
    }
}
