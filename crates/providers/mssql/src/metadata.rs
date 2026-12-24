//! Catalog queries and T-SQL preview helpers used by the MSSQL provider.

use kestrel_core::sql_guard::Dialect;
use kestrel_core::{TableRef, select_preview_dialect};

pub use kestrel_core::sql_util::quote_tsql_ident as quote_ident;

/// Lists databases that are online and accessible to the current login.
pub const LIST_DATABASES: &str = "\
SELECT name
FROM sys.databases
WHERE state = 0
  AND HAS_DBACCESS(name) = 1
ORDER BY name";

/// Lists user tables and views.
///
/// `@P1` is an optional schema name; passing `NULL` lists every schema.
pub const LIST_TABLES: &str = "\
SELECT s.name AS schema_name,
       o.name AS object_name,
       o.type AS object_type,
       p.row_count AS row_count
FROM sys.objects AS o
JOIN sys.schemas AS s ON s.schema_id = o.schema_id
LEFT JOIN (SELECT object_id, SUM(rows) AS row_count
           FROM sys.partitions WHERE index_id IN (0, 1)
           GROUP BY object_id) AS p ON p.object_id = o.object_id AND o.type = 'U'
WHERE o.type IN ('U', 'V')
  AND o.is_ms_shipped = 0
  AND (@P1 IS NULL OR s.name = @P1)
ORDER BY s.name, o.name";

/// Lists user functions and stored procedures.
///
/// `@P1` is an optional schema name; passing `NULL` lists every schema.
pub const LIST_ROUTINES: &str = "\
SELECT s.name AS schema_name, o.name AS routine_name, o.type AS object_type
FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id
WHERE o.type IN ('P','PC','FN','IF','TF','FS','FT') AND o.is_ms_shipped = 0
  AND (@P1 IS NULL OR s.name = @P1)
ORDER BY s.name, o.name";

/// Loads the source definition of a routine by schema and name.
///
/// `@P1` is the schema name and `@P2` the routine name.
pub const ROUTINE_DEFINITION: &str = "\
SELECT OBJECT_DEFINITION(o.object_id) AS definition, o.type AS object_type,
       CAST(OBJECTPROPERTY(o.object_id, 'IsEncrypted') AS int) AS is_encrypted
FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id
WHERE s.name = @P1 AND o.name = @P2";

/// Lists user sequences with their numeric bounds and current value.
///
/// `@P1` is an optional schema name; passing `NULL` lists every schema.
pub const LIST_SEQUENCES: &str = "\
SELECT s.name AS schema_name, q.name AS sequence_name,
       COALESCE(TYPE_NAME(q.user_type_id), TYPE_NAME(q.system_type_id), N'') AS data_type,
       CONVERT(nvarchar(64), q.start_value) AS start_value,
       CONVERT(nvarchar(64), q.increment) AS increment,
       CONVERT(nvarchar(64), q.current_value) AS current_value
FROM sys.sequences q JOIN sys.schemas s ON s.schema_id = q.schema_id
WHERE (@P1 IS NULL OR s.name = @P1)
ORDER BY s.name, q.name";

/// Lists visible server principals and whether the caller can see every definition.
pub const LIST_SERVER_PRINCIPALS: &str = "\
SELECT p.name AS name,
       p.type AS type_code,
       p.type_desc AS type_desc,
       CAST(CASE WHEN p.type = 'R' THEN 1 ELSE 0 END AS bit) AS is_role,
       CAST(CASE WHEN p.is_fixed_role = 1 THEN 1 ELSE 0 END AS bit) AS is_fixed,
       CAST(CASE WHEN p.is_disabled = 1 THEN 1 ELSE 0 END AS bit) AS is_disabled,
       p.default_database_name AS default_database,
       CAST(NULL AS sysname) AS default_schema,
       CAST(CASE WHEN p.type IN ('S', 'U', 'G', 'E', 'X') THEN p.name ELSE NULL END AS sysname) AS login_name,
       owner_p.name AS owner,
       HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW ANY DEFINITION') AS can_view_all
FROM sys.server_principals AS p
LEFT JOIN sys.server_principals AS owner_p ON owner_p.principal_id = p.owning_principal_id
WHERE p.type IN ('S', 'U', 'G', 'E', 'X', 'R')
  AND p.name NOT LIKE N'##%'
ORDER BY p.name";

/// Lists linked servers without ever selecting `provider_string`.
pub const LIST_LINKED_SERVERS: &str = "\
SELECT s.name AS name,
       s.product AS product,
       s.provider AS provider,
       s.data_source AS data_source,
       s.catalog AS catalog
FROM sys.servers AS s
WHERE s.is_linked = 1
ORDER BY s.name";

/// Lists visible database principals and whether the caller can see every definition.
pub const LIST_DATABASE_PRINCIPALS: &str = "\
SELECT p.name AS name,
       p.type AS type_code,
       p.type_desc AS type_desc,
       CAST(CASE WHEN p.type = 'R' THEN 1 ELSE 0 END AS bit) AS is_role,
       CAST(CASE WHEN p.is_fixed_role = 1 THEN 1 ELSE 0 END AS bit) AS is_fixed,
       CAST(CASE WHEN l.is_disabled = 1 THEN 1 ELSE 0 END AS bit) AS is_disabled,
       CAST(NULL AS sysname) AS default_database,
       p.default_schema_name AS default_schema,
       l.name AS login_name,
       owner_p.name AS owner,
       HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DEFINITION') AS can_view_all
FROM sys.database_principals AS p
LEFT JOIN sys.server_principals AS l ON l.sid = p.sid
LEFT JOIN sys.database_principals AS owner_p ON owner_p.principal_id = p.owning_principal_id
WHERE p.type IN ('S', 'U', 'G', 'E', 'X', 'R')
  AND p.name NOT IN (N'sys', N'INFORMATION_SCHEMA')
ORDER BY p.name";

/// Lists server roles the given server principal is a member of.
///
/// `@P1` is the principal name.
pub const SERVER_PRINCIPAL_ROLES: &str = "\
SELECT r.name AS role_name
FROM sys.server_role_members AS rm
JOIN sys.server_principals AS m ON m.principal_id = rm.member_principal_id
JOIN sys.server_principals AS r ON r.principal_id = rm.role_principal_id
WHERE m.name = @P1
ORDER BY r.name";

/// Lists database roles the given database principal is a member of.
///
/// `@P1` is the principal name.
pub const DATABASE_PRINCIPAL_ROLES: &str = "\
SELECT r.name AS role_name
FROM sys.database_role_members AS rm
JOIN sys.database_principals AS m ON m.principal_id = rm.member_principal_id
JOIN sys.database_principals AS r ON r.principal_id = rm.role_principal_id
WHERE m.name = @P1
ORDER BY r.name";

/// Lists server-level permissions granted directly to one server principal.
///
/// `@P1` is the principal name.
pub const SERVER_PRINCIPAL_PERMISSIONS: &str = "\
SELECT p.state_desc AS state,
       p.permission_name AS permission,
       p.class_desc AS class,
       CASE
         WHEN p.class = 100 THEN CAST(NULL AS nvarchar(256))
         WHEN p.class = 101 THEN CAST(SUSER_NAME(p.major_id) AS nvarchar(256))
         ELSE CAST(p.major_id AS nvarchar(64))
       END AS securable
FROM sys.server_permissions AS p
JOIN sys.server_principals AS g ON g.principal_id = p.grantee_principal_id
WHERE g.name = @P1
ORDER BY p.class_desc, p.permission_name, p.major_id";

/// Lists database-level permissions granted directly to one database principal.
///
/// `@P1` is the principal name.
pub const DATABASE_PRINCIPAL_PERMISSIONS: &str = "\
SELECT p.state_desc AS state,
       p.permission_name AS permission,
       p.class_desc AS class,
       CASE
         WHEN p.class = 0 THEN CAST(NULL AS nvarchar(256))
         WHEN p.class = 1 THEN CAST(
           OBJECT_SCHEMA_NAME(p.major_id) + N'.' + OBJECT_NAME(p.major_id)
           + COALESCE(N' (' + COL_NAME(p.major_id, NULLIF(p.minor_id, 0)) + N')', N'')
           AS nvarchar(256)
         )
         WHEN p.class = 3 THEN CAST(SCHEMA_NAME(p.major_id) AS nvarchar(256))
         WHEN p.class = 4 THEN CAST(USER_NAME(p.major_id) AS nvarchar(256))
         ELSE CAST(p.major_id AS nvarchar(64))
       END AS securable
FROM sys.database_permissions AS p
JOIN sys.database_principals AS g ON g.principal_id = p.grantee_principal_id
WHERE g.name = @P1
ORDER BY p.class_desc, p.permission_name, p.major_id";

/// Loads triggers with one row per firing event.
///
/// `@P1` is the parent object id.
pub const OBJECT_TRIGGERS: &str = "\
SELECT t.name AS trigger_name, t.is_instead_of_trigger, t.is_disabled, e.type_desc AS event_name
FROM sys.triggers t LEFT JOIN sys.trigger_events e ON e.object_id = t.object_id
WHERE t.parent_id = @P1 ORDER BY t.name, e.type";

/// Describes the columns of a table or view.
///
/// `@P1` is the object name and `@P2` is the optional schema name.
pub const DESCRIBE_TABLE: &str = "\
SELECT c.name AS column_name,
       t.name AS type_name,
       c.is_nullable
FROM sys.columns AS c
JOIN sys.types AS t ON t.user_type_id = c.user_type_id
JOIN sys.objects AS o ON o.object_id = c.object_id
JOIN sys.schemas AS s ON s.schema_id = o.schema_id
WHERE o.name = @P1
  AND (@P2 IS NULL OR s.name = @P2)
ORDER BY c.column_id";

/// Returns the first result-set columns described by SQL Server for a query.
///
/// `@P1` is the query text.
pub const EDIT_RESULT_COLUMNS: &str = "\
SELECT column_ordinal,
       source_database,
       source_schema,
       source_table,
       source_column,
       system_type_name,
       is_nullable,
       is_computed_column,
       is_identity_column
FROM sys.dm_exec_describe_first_result_set(@P1, NULL, 1)
WHERE is_hidden = 0
ORDER BY column_ordinal";

/// Verifies that the parsed table name resolves to the same user table described by the DMV.
///
/// `@P1` is the parsed table name, `@P2` the schema and `@P3` the table name.
pub const EDIT_TABLE_OBJECT: &str = "\
SELECT DB_NAME() AS database_name,
       OBJECT_ID(@P1) AS parsed_object_id,
       src.object_id AS source_object_id,
       src.type AS source_type
FROM (SELECT 1 AS marker) AS anchor
LEFT JOIN sys.objects AS src
  ON src.object_id = OBJECT_ID(QUOTENAME(@P2) + N'.' + QUOTENAME(@P3))";

/// Loads primary key columns in key order.
///
/// `@P1` is the schema and `@P2` the table name.
pub const EDIT_PRIMARY_KEY: &str = "\
SELECT c.column_id,
       c.name AS column_name
FROM sys.indexes AS i
JOIN sys.index_columns AS ic
  ON ic.object_id = i.object_id
 AND ic.index_id = i.index_id
JOIN sys.columns AS c
  ON c.object_id = ic.object_id
 AND c.column_id = ic.column_id
WHERE i.object_id = OBJECT_ID(QUOTENAME(@P1) + N'.' + QUOTENAME(@P2))
  AND i.is_primary_key = 1
  AND ic.is_included_column = 0
ORDER BY ic.key_ordinal";

/// Loads column type / UDT metadata for the edited table.
///
/// `@P1` is the schema and `@P2` the table name.
pub const EDIT_TABLE_COLUMNS: &str = "\
SELECT c.name AS column_name,
       ty.name AS type_name,
       ty.is_user_defined
FROM sys.columns AS c
JOIN sys.types AS ty ON ty.user_type_id = c.user_type_id
WHERE c.object_id = OBJECT_ID(QUOTENAME(@P1) + N'.' + QUOTENAME(@P2))";

/// Resolves a quoted object name to its object id and reports the current database name.
///
/// `@P1` is the qualified, quoted object name. Returns NULL object_id when the object does not
/// exist.
pub const RESOLVE_OBJECT: &str = "\
SELECT OBJECT_ID(@P1) AS object_id,
       DB_NAME() AS database_name";

/// Loads the header metadata of an object by id.
///
/// `@P1` is the object id.
pub const OBJECT_HEADER: &str = "\
SELECT s.name AS schema_name,
       o.name AS object_name,
       o.type AS object_type,
       o.type_desc AS type_desc
FROM sys.objects AS o
JOIN sys.schemas AS s ON s.schema_id = o.schema_id
WHERE o.object_id = @P1";

/// Loads the columns of an object by id, including default, identity, and primary-key flags.
///
/// `@P1` is the object id.
pub const OBJECT_COLUMNS: &str = "\
SELECT c.name AS column_name,
       t.name AS type_name,
       CAST(c.max_length AS int) AS max_length,
       CAST(c.precision AS int) AS precision,
       CAST(c.scale AS int) AS scale,
       c.is_nullable,
       dc.definition AS default_definition,
       c.is_identity,
       CAST(CASE WHEN EXISTS (
           SELECT 1
           FROM sys.indexes AS i
           JOIN sys.index_columns AS ic
             ON ic.object_id = i.object_id
            AND ic.index_id = i.index_id
           WHERE i.object_id = c.object_id
             AND i.is_primary_key = 1
             AND ic.column_id = c.column_id
       ) THEN 1 ELSE 0 END AS bit) AS is_pk
FROM sys.columns AS c
JOIN sys.types AS t ON c.user_type_id = t.user_type_id
LEFT JOIN sys.default_constraints AS dc ON dc.object_id = c.default_object_id
WHERE c.object_id = @P1
ORDER BY c.column_id";

/// Loads index columns of an object by id, separating key and included columns.
///
/// `@P1` is the object id.
pub const OBJECT_INDEXES: &str = "\
SELECT i.name AS index_name,
       i.is_unique,
       i.is_primary_key,
       ic.is_included_column,
       CAST(ic.key_ordinal AS int) AS key_ordinal,
       CAST(ic.index_column_id AS int) AS index_column_id,
       c.name AS column_name
FROM sys.indexes AS i
JOIN sys.index_columns AS ic
  ON ic.object_id = i.object_id
 AND ic.index_id = i.index_id
JOIN sys.columns AS c
  ON c.object_id = ic.object_id
 AND c.column_id = ic.column_id
WHERE i.object_id = @P1
  AND i.name IS NOT NULL
ORDER BY i.index_id, ic.is_included_column, ic.key_ordinal, ic.index_column_id";

/// Loads outgoing and incoming foreign keys of an object by id.
///
/// `@P1` is the object id.
pub const OBJECT_FOREIGN_KEYS: &str = "\
SELECT fk.name AS constraint_name,
       ps.name AS schema_name,
       pt.name AS table_name,
       pc.name AS column_name,
       rs.name AS ref_schema,
       rt.name AS ref_table,
       rc.name AS ref_column,
       CAST(fkc.constraint_column_id AS int) AS ordinal,
       CAST(CASE WHEN fk.parent_object_id = @P1 THEN 0 ELSE 1 END AS bit) AS incoming
FROM sys.foreign_keys AS fk
JOIN sys.foreign_key_columns AS fkc ON fkc.constraint_object_id = fk.object_id
JOIN sys.objects AS pt ON pt.object_id = fkc.parent_object_id
JOIN sys.schemas AS ps ON ps.schema_id = pt.schema_id
JOIN sys.columns AS pc
  ON pc.object_id = fkc.parent_object_id
 AND pc.column_id = fkc.parent_column_id
JOIN sys.objects AS rt ON rt.object_id = fkc.referenced_object_id
JOIN sys.schemas AS rs ON rs.schema_id = rt.schema_id
JOIN sys.columns AS rc
  ON rc.object_id = fkc.referenced_object_id
 AND rc.column_id = fkc.referenced_column_id
WHERE fk.parent_object_id = @P1
   OR fk.referenced_object_id = @P1
ORDER BY CAST(CASE WHEN fk.parent_object_id = @P1 THEN 0 ELSE 1 END AS bit),
         fk.name,
         fkc.constraint_column_id";

/// Estimates the row count of an object, falling back to NULL without DMV permission.
///
/// `@P1` is the object id.
pub const OBJECT_ROW_COUNT: &str = "\
BEGIN TRY
    SELECT SUM(row_count) AS row_count
    FROM sys.dm_db_partition_stats
    WHERE object_id = @P1
      AND index_id IN (0, 1)
END TRY
BEGIN CATCH
    SELECT CAST(NULL AS bigint) AS row_count
END CATCH";

/// Lists up to `MAX_DIAGRAM_TABLES + 1` user tables for a database-wide diagram.
pub const DIAGRAM_TABLES_DATABASE: &str = "\
SELECT TOP (151)
       t.object_id AS object_id,
       s.name AS schema_name,
       t.name AS table_name
FROM sys.tables AS t
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
WHERE t.is_ms_shipped = 0
ORDER BY s.name, t.name";

/// Lists up to `MAX_DIAGRAM_TABLES + 1` user tables in one schema for a diagram.
///
/// `@P1` is the schema name.
pub const DIAGRAM_TABLES_SCHEMA: &str = "\
SELECT TOP (151)
       t.object_id AS object_id,
       s.name AS schema_name,
       t.name AS table_name
FROM sys.tables AS t
JOIN sys.schemas AS s ON s.schema_id = t.schema_id
WHERE t.is_ms_shipped = 0
  AND s.name = @P1
ORDER BY s.name, t.name";

/// Builds the diagram query listing explicitly selected user tables.
///
/// AT MOST 151 table ids are referenced (`@P1`, `@P2`, ... are alternating schema and table
/// names). With `count == 0` the query matches no rows.
pub fn diagram_tables_selected_sql(count: usize) -> String {
    let count = count.min(151);
    let filter = if count == 0 {
        "1 = 0".to_string()
    } else {
        (0..count)
            .map(|index| {
                format!(
                    "(s.name = @P{} AND t.name = @P{})",
                    index * 2 + 1,
                    index * 2 + 2
                )
            })
            .collect::<Vec<_>>()
            .join(" OR ")
    };
    format!(
        "SELECT TOP (151) \
                t.object_id AS object_id, \
                s.name AS schema_name, \
                t.name AS table_name \
         FROM sys.tables AS t \
         JOIN sys.schemas AS s ON s.schema_id = t.schema_id \
         WHERE t.is_ms_shipped = 0 \
           AND ({filter}) \
         ORDER BY s.name, t.name"
    )
}

/// Loads a focus table plus its direct 1-hop foreign-key neighbors for a diagram.
///
/// `@P1` is the quoted focus table name. The focus table is always first so truncation keeps it.
pub const DIAGRAM_TABLES_FOCUS: &str = "\
WITH focus AS (
    SELECT t.object_id, s.name AS schema_name, t.name AS table_name
    FROM sys.tables AS t
    JOIN sys.schemas AS s ON s.schema_id = t.schema_id
    WHERE t.object_id = OBJECT_ID(@P1)
      AND t.is_ms_shipped = 0
),
neighbors AS (
    SELECT DISTINCT nb.object_id, ns.name AS schema_name, nb.name AS table_name
    FROM sys.foreign_keys AS fk
    JOIN sys.tables AS nb
      ON nb.object_id = CASE
             WHEN fk.parent_object_id = OBJECT_ID(@P1)
                 THEN fk.referenced_object_id
             ELSE fk.parent_object_id
         END
    JOIN sys.schemas AS ns ON ns.schema_id = nb.schema_id
    WHERE (fk.parent_object_id = OBJECT_ID(@P1)
           OR fk.referenced_object_id = OBJECT_ID(@P1))
      AND nb.object_id <> OBJECT_ID(@P1)
      AND nb.is_ms_shipped = 0
)
SELECT TOP (151) object_id, schema_name, table_name
FROM (
    SELECT object_id, schema_name, table_name, 0 AS priority FROM focus
    UNION ALL
    SELECT object_id, schema_name, table_name, 1 AS priority FROM neighbors
) AS combined
ORDER BY priority, schema_name, table_name";

/// Template for loading columns (with PK/FK flags) of a diagram's table set.
///
/// `{ids}` is replaced with a comma-separated list of `@Pn` placeholders.
pub const DIAGRAM_COLUMNS_TEMPLATE: &str = "\
SELECT c.object_id AS object_id,
       CAST(c.column_id AS int) AS ordinal,
       c.name AS column_name,
       t.name AS type_name,
       CAST(c.max_length AS int) AS max_length,
       CAST(c.precision AS int) AS precision,
       CAST(c.scale AS int) AS scale,
       c.is_nullable,
       CAST(CASE WHEN EXISTS (
           SELECT 1
           FROM sys.indexes AS i
           JOIN sys.index_columns AS ic
             ON ic.object_id = i.object_id
            AND ic.index_id = i.index_id
           WHERE i.object_id = c.object_id
             AND i.is_primary_key = 1
             AND ic.column_id = c.column_id
       ) THEN 1 ELSE 0 END AS bit) AS is_pk,
       CAST(CASE WHEN EXISTS (
           SELECT 1
           FROM sys.foreign_key_columns AS fkc
           WHERE fkc.parent_object_id = c.object_id
             AND fkc.parent_column_id = c.column_id
       ) THEN 1 ELSE 0 END AS bit) AS is_fk
FROM sys.columns AS c
JOIN sys.types AS t ON c.user_type_id = t.user_type_id
WHERE c.object_id IN ({ids})
ORDER BY c.object_id, c.column_id";

/// Template for loading every foreign key whose endpoints are both in a diagram's table set.
///
/// `{ids}` is replaced with a comma-separated list of `@Pn` placeholders.
pub const DIAGRAM_FOREIGN_KEYS_TEMPLATE: &str = "\
SELECT fk.name AS constraint_name,
       ps.name AS schema_name,
       pt.name AS table_name,
       pc.name AS column_name,
       rs.name AS ref_schema,
       rt.name AS ref_table,
       rc.name AS ref_column,
       CAST(fkc.constraint_column_id AS int) AS ordinal
FROM sys.foreign_keys AS fk
JOIN sys.foreign_key_columns AS fkc ON fkc.constraint_object_id = fk.object_id
JOIN sys.objects AS pt ON pt.object_id = fkc.parent_object_id
JOIN sys.schemas AS ps ON ps.schema_id = pt.schema_id
JOIN sys.columns AS pc
  ON pc.object_id = fkc.parent_object_id
 AND pc.column_id = fkc.parent_column_id
JOIN sys.objects AS rt ON rt.object_id = fkc.referenced_object_id
JOIN sys.schemas AS rs ON rs.schema_id = rt.schema_id
JOIN sys.columns AS rc
  ON rc.object_id = fkc.referenced_object_id
 AND rc.column_id = fkc.referenced_column_id
WHERE fk.parent_object_id IN ({ids})
  AND fk.referenced_object_id IN ({ids})
ORDER BY fk.object_id, fkc.constraint_column_id";

/// Builds the diagram columns query for a placeholder list.
pub fn diagram_columns_sql(placeholders: &str) -> String {
    DIAGRAM_COLUMNS_TEMPLATE.replace("{ids}", placeholders)
}

/// Builds the diagram foreign-keys query for a placeholder list.
pub fn diagram_foreign_keys_sql(placeholders: &str) -> String {
    DIAGRAM_FOREIGN_KEYS_TEMPLATE.replace("{ids}", placeholders)
}

/// Maps `sys.objects.type` to the kind label Kestrel renders in the object explorer.
pub fn object_kind_label(object_type: &str) -> &'static str {
    match object_type.trim() {
        "U" => "table",
        "V" => "view",
        _ => "object",
    }
}

/// Builds `SELECT TOP (n) * FROM [schema].[table]` with bracket-quoted identifiers.
///
/// `limit` is numeric, so it cannot inject SQL; identifiers are escaped by [`quote_ident`].
pub fn preview_sql(table: &TableRef, limit: usize) -> String {
    select_preview_dialect(table, limit, Dialect::TSql)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(schema: Option<&str>, name: &str) -> TableRef {
        TableRef {
            schema: schema.map(str::to_string),
            name: name.to_string(),
            kind: "table".to_string(),
            row_estimate: None,
        }
    }

    #[test]
    fn catalog_queries_target_system_views() {
        assert!(LIST_DATABASES.contains("sys.databases"));
        assert!(LIST_DATABASES.contains("state = 0"));
        assert!(LIST_DATABASES.contains("HAS_DBACCESS(name) = 1"));

        assert!(LIST_TABLES.contains("sys.objects"));
        assert!(LIST_TABLES.contains("sys.schemas"));
        assert!(LIST_TABLES.contains("o.type IN ('U', 'V')"));
        assert!(LIST_TABLES.contains("@P1"));
        assert!(LIST_TABLES.contains("sys.partitions"));
        assert!(!LIST_TABLES.contains("dm_db_partition_stats"));
        assert!(LIST_ROUTINES.contains("is_ms_shipped = 0"));
        assert!(ROUTINE_DEFINITION.contains("OBJECT_DEFINITION"));
        assert!(ROUTINE_DEFINITION.contains("IsEncrypted"));
        assert!(LIST_SEQUENCES.contains("sys.sequences"));
        assert!(LIST_SEQUENCES.contains("COALESCE(TYPE_NAME(q.user_type_id)"));
        assert!(LIST_SEQUENCES.contains("TYPE_NAME(q.system_type_id)"));
        assert!(OBJECT_TRIGGERS.contains("sys.trigger_events"));

        assert!(LIST_SERVER_PRINCIPALS.contains("sys.server_principals"));
        assert!(LIST_SERVER_PRINCIPALS.contains("p.type IN ('S', 'U', 'G', 'E', 'X', 'R')"));
        assert!(LIST_SERVER_PRINCIPALS.contains("p.name NOT LIKE N'##%'"));
        assert!(
            LIST_SERVER_PRINCIPALS
                .contains("HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW ANY DEFINITION') AS can_view_all")
        );
        assert!(LIST_LINKED_SERVERS.contains("sys.servers"));
        assert!(LIST_LINKED_SERVERS.contains("is_linked = 1"));
        assert!(!LIST_LINKED_SERVERS.contains("provider_string"));
        assert!(LIST_DATABASE_PRINCIPALS.contains("sys.database_principals"));
        assert!(LIST_DATABASE_PRINCIPALS.contains("p.type IN ('S', 'U', 'G', 'E', 'X', 'R')"));
        assert!(LIST_DATABASE_PRINCIPALS.contains("NOT IN (N'sys', N'INFORMATION_SCHEMA')"));
        assert!(LIST_DATABASE_PRINCIPALS.contains(
            "HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DEFINITION') AS can_view_all"
        ));
        assert!(SERVER_PRINCIPAL_ROLES.contains("sys.server_role_members"));
        assert!(DATABASE_PRINCIPAL_ROLES.contains("sys.database_role_members"));
        assert!(SERVER_PRINCIPAL_PERMISSIONS.contains("sys.server_permissions"));
        assert!(SERVER_PRINCIPAL_PERMISSIONS.contains("p.class = 100"));
        assert!(SERVER_PRINCIPAL_PERMISSIONS.contains("p.class = 101"));
        assert!(SERVER_PRINCIPAL_PERMISSIONS.contains("SUSER_NAME(p.major_id)"));
        assert!(!SERVER_PRINCIPAL_PERMISSIONS.contains("= 'S'"));
        assert!(DATABASE_PRINCIPAL_PERMISSIONS.contains("sys.database_permissions"));
        assert!(DATABASE_PRINCIPAL_PERMISSIONS.contains("OBJECT_SCHEMA_NAME"));
        assert!(DATABASE_PRINCIPAL_PERMISSIONS.contains("COL_NAME"));
        assert!(DATABASE_PRINCIPAL_PERMISSIONS.contains("@P1"));

        assert!(DESCRIBE_TABLE.contains("sys.columns"));
        assert!(DESCRIBE_TABLE.contains("sys.types"));
        assert!(DESCRIBE_TABLE.contains("@P1"));
        assert!(DESCRIBE_TABLE.contains("@P2"));

        assert!(EDIT_RESULT_COLUMNS.contains("dm_exec_describe_first_result_set"));
        assert!(EDIT_RESULT_COLUMNS.contains("is_hidden = 0"));
        assert!(EDIT_RESULT_COLUMNS.contains("is_computed_column"));
        assert!(EDIT_TABLE_OBJECT.contains("DB_NAME()"));
        assert!(EDIT_TABLE_OBJECT.contains("OBJECT_ID"));
        assert!(EDIT_PRIMARY_KEY.contains("is_primary_key = 1"));
        assert!(EDIT_PRIMARY_KEY.contains("sys.index_columns"));
        assert!(EDIT_TABLE_COLUMNS.contains("is_user_defined"));
    }

    #[test]
    fn maps_object_types_to_kinds() {
        assert_eq!(object_kind_label("U"), "table");
        assert_eq!(object_kind_label("U "), "table");
        assert_eq!(object_kind_label("V"), "view");
        assert_eq!(object_kind_label("V "), "view");
        assert_eq!(object_kind_label("P"), "object");
        assert_eq!(object_kind_label(""), "object");
    }

    #[test]
    fn quotes_brackets() {
        assert_eq!(quote_ident("users"), "[users]");
        assert_eq!(quote_ident("dbo"), "[dbo]");
        assert_eq!(quote_ident("we]ird"), "[we]]ird]");
        assert_eq!(quote_ident("a]]b"), "[a]]]]b]");
    }

    #[test]
    fn preview_uses_top_and_brackets() {
        assert_eq!(
            preview_sql(&table(Some("dbo"), "users"), 100),
            "SELECT TOP (100) * FROM [dbo].[users]"
        );
        assert_eq!(
            preview_sql(&table(None, "users"), 10),
            "SELECT TOP (10) * FROM [users]"
        );
    }

    #[test]
    fn preview_escapes_closing_brackets() {
        assert_eq!(
            preview_sql(&table(Some("dbo"), "we]ird"), 5),
            "SELECT TOP (5) * FROM [dbo].[we]]ird]"
        );
        assert_eq!(
            preview_sql(&table(Some("sch]ema"), "t"), 1),
            "SELECT TOP (1) * FROM [sch]]ema].[t]"
        );
    }

    #[test]
    fn selected_table_diagram_query_pairs_schema_and_table_parameters() {
        let sql = diagram_tables_selected_sql(2);
        assert!(sql.contains("TOP (151)"), "{sql}");
        assert!(sql.contains("is_ms_shipped = 0"), "{sql}");
        assert!(
            sql.contains("(s.name = @P1 AND t.name = @P2) OR (s.name = @P3 AND t.name = @P4)"),
            "{sql}"
        );
        assert!(!sql.contains("@P5"), "{sql}");

        let empty = diagram_tables_selected_sql(0);
        assert!(empty.contains("1 = 0"), "{empty}");

        let capped = diagram_tables_selected_sql(200);
        assert!(capped.contains("@P302"), "capped to 151 pairs: {capped}");
        assert!(!capped.contains("@P303"), "{capped}");
    }
}
