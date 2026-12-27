//! Catalog queries used by the MySQL provider.
//!
//! MySQL has no schema level below the database: `information_schema` calls databases schemas.

/// Lists accessible databases, system databases last.
///
/// The first one becomes the start database of profiles that do not name one.
pub const LIST_DATABASES: &str = "\
SELECT schema_name
FROM information_schema.schemata
ORDER BY LOWER(schema_name) IN ('information_schema', 'mysql', 'performance_schema', 'sys'),
         schema_name";

/// Lists tables and views with the storage engine's row estimate.
///
/// The parameter is an optional database name; `NULL` lists the current database. MariaDB
/// sequences also appear in this catalog and are left out.
pub const LIST_TABLES: &str = "\
SELECT table_name, table_type, table_rows
FROM information_schema.tables
WHERE table_schema = COALESCE(?, DATABASE())
  AND table_type <> 'SEQUENCE'
ORDER BY table_name";

/// Lists the columns of one relation.
///
/// Parameters are an optional database name and the relation name.
pub const DESCRIBE_TABLE: &str = "\
SELECT column_name, column_type, is_nullable
FROM information_schema.columns
WHERE table_schema = COALESCE(?, DATABASE())
  AND table_name = ?
ORDER BY ordinal_position";

/// Describes the table behind an editable result.
///
/// Parameters are the database and table name.
pub const EDIT_TABLE: &str = "\
SELECT t.table_type, COALESCE(e.transactions, 'NO') = 'YES'
FROM information_schema.tables t
LEFT JOIN information_schema.engines e ON e.engine = t.engine
WHERE t.table_schema = ? AND t.table_name = ?";

/// Lists the columns of the table behind an editable result.
///
/// Parameters are the database and table name.
pub const EDIT_COLUMNS: &str = "\
SELECT table_name, column_name, data_type, column_type, is_nullable, extra
FROM information_schema.columns
WHERE table_schema = ? AND table_name = ?
ORDER BY ordinal_position";

/// Lists the primary key columns of the table behind an editable result.
///
/// Parameters are the database and table name. This is not joined to [`EDIT_COLUMNS`], because
/// MariaDB then reads the indexes of every database.
pub const EDIT_KEY: &str = "\
SELECT table_name, column_name, seq_in_index
FROM information_schema.statistics
WHERE table_schema = ? AND table_name = ? AND index_name = 'PRIMARY'";

/// Converts a catalog `table_type` to the kind shown in the explorer.
pub fn table_kind(table_type: &str) -> &'static str {
    match table_type {
        "VIEW" | "SYSTEM VIEW" => "view",
        // `BASE TABLE` and MariaDB's `SYSTEM VERSIONED`.
        _ => "table",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_types_map_to_explorer_kinds() {
        assert_eq!(table_kind("BASE TABLE"), "table");
        assert_eq!(table_kind("SYSTEM VERSIONED"), "table");
        assert_eq!(table_kind("VIEW"), "view");
        assert_eq!(table_kind("SYSTEM VIEW"), "view");
    }
}
