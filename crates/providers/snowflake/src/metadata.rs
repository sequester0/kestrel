//! Catalog queries used by the Snowflake explorer.

use kestrel_core::quote_ident;

/// Connectivity probe.
pub const TEST_CONNECTION: &str = "SELECT 1";

/// Lists databases visible to the connection's role.
pub const LIST_DATABASES: &str = "SHOW DATABASES";

/// Builds the tables/views query scoped to an optional database and schema.
pub fn list_tables_sql(database: Option<&str>, schema: Option<&str>) -> String {
    let source = information_schema_source(database, "TABLES");
    let mut sql = format!(
        "SELECT table_schema, table_name, table_type, row_count FROM {source} \
         WHERE table_schema <> 'INFORMATION_SCHEMA'"
    );
    if let Some(schema) = schema.map(str::trim).filter(|schema| !schema.is_empty()) {
        sql.push_str(" AND table_schema = ");
        sql.push_str(&literal(schema));
    }
    sql.push_str(" ORDER BY table_schema, table_name");
    sql
}

/// Builds the columns query for one table. `schema` is required by the explorer; when missing,
/// the current schema is used.
pub fn describe_table_sql(database: Option<&str>, schema: Option<&str>, table: &str) -> String {
    let source = information_schema_source(database, "COLUMNS");
    let schema_predicate = match schema.map(str::trim).filter(|schema| !schema.is_empty()) {
        Some(schema) => format!("table_schema = {}", literal(schema)),
        None => "table_schema = CURRENT_SCHEMA()".to_string(),
    };
    format!(
        "SELECT column_name, data_type, is_nullable, ordinal_position FROM {source} \
         WHERE {schema_predicate} AND table_name = {} ORDER BY ordinal_position",
        literal(table)
    )
}

/// Maps a Snowflake `TABLE_TYPE` to the kind label Kestrel's explorer understands.
pub fn table_kind(table_type: &str) -> &'static str {
    if table_type.to_ascii_uppercase().contains("VIEW") {
        "view"
    } else {
        "table"
    }
}

fn information_schema_source(database: Option<&str>, object: &str) -> String {
    match database
        .map(str::trim)
        .filter(|database| !database.is_empty())
    {
        Some(database) => format!("{}.INFORMATION_SCHEMA.{object}", quote_ident(database)),
        None => format!("INFORMATION_SCHEMA.{object}"),
    }
}

/// Renders a Snowflake single-quoted string literal. Backslash starts an escape in Snowflake
/// strings, so both the backslash and the quote are doubled.
fn literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for character in value.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("''"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_quote_database_and_escape_literals() {
        assert_eq!(
            list_tables_sql(Some("ANALYTICS"), Some("PUBLIC")),
            "SELECT table_schema, table_name, table_type, row_count FROM \
             \"ANALYTICS\".INFORMATION_SCHEMA.TABLES WHERE table_schema <> \
             'INFORMATION_SCHEMA' AND table_schema = 'PUBLIC' ORDER BY table_schema, table_name"
        );
        let sql = describe_table_sql(Some("ANALYTICS"), Some("we'ird\\schema"), "t'able");
        assert!(sql.contains("table_schema = 'we''ird\\\\schema'"));
        assert!(sql.contains("table_name = 't''able'"));
    }

    #[test]
    fn table_types_map_to_explorer_kinds() {
        assert_eq!(table_kind("BASE TABLE"), "table");
        assert_eq!(table_kind("VIEW"), "view");
        assert_eq!(table_kind("MATERIALIZED VIEW"), "view");
    }
}
