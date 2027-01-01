//! Catalog queries used by the ClickHouse explorer.

/// Lists every database visible to the connection.
pub const LIST_DATABASES: &str = "SELECT name FROM system.databases ORDER BY name";

/// Lists tables and views in one database.
pub const LIST_TABLES: &str = "SELECT name, engine, total_rows FROM system.tables \
     WHERE database = {database:String} ORDER BY name";

/// Lists columns of one table in declaration order.
pub const DESCRIBE_TABLE: &str = "SELECT name, type FROM system.columns \
     WHERE database = {database:String} AND table = {table:String} ORDER BY position";

/// Connectivity probe.
pub const TEST_CONNECTION: &str = "SELECT 1";

/// Maps a ClickHouse table engine to the explorer's display kind.
pub fn engine_kind(engine: &str) -> &'static str {
    if engine.to_ascii_lowercase().contains("view") {
        "view"
    } else {
        "table"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_use_clickhouse_parameter_binding_and_system_tables() {
        assert!(LIST_DATABASES.contains("system.databases"));
        assert!(LIST_TABLES.contains("system.tables"));
        assert!(LIST_TABLES.contains("{database:String}"));
        assert!(DESCRIBE_TABLE.contains("system.columns"));
        assert!(DESCRIBE_TABLE.contains("{database:String}"));
        assert!(DESCRIBE_TABLE.contains("{table:String}"));
        assert_eq!(TEST_CONNECTION, "SELECT 1");
    }

    #[test]
    fn maps_view_engines() {
        for engine in ["View", "MaterializedView", "LiveView", "WindowView"] {
            assert_eq!(engine_kind(engine), "view", "{engine}");
        }
        for engine in ["MergeTree", "Memory", "ReplacingMergeTree", ""] {
            assert_eq!(engine_kind(engine), "table", "{engine}");
        }
    }
}
