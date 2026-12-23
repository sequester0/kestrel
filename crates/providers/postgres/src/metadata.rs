//! Catalog queries used by the PostgreSQL provider.

/// Lists connectable, non-template databases.
pub const LIST_DATABASES: &str = "\
SELECT datname AS database_name
FROM pg_catalog.pg_database
WHERE datallowconn
  AND NOT datistemplate
ORDER BY datname";

/// Lists tables, partitioned tables, views, materialized views and foreign tables.
///
/// `$1` is an optional schema name. Passing `NULL` lists every user schema.
pub const LIST_TABLES: &str = "\
SELECT n.nspname AS schema_name,
       c.relname AS relation_name,
       c.relkind::text AS relkind,
       CASE
         WHEN c.relkind NOT IN ('r','p','m') THEN NULL
         WHEN c.relkind = 'p' AND c.reltuples <= 0 THEN (
           SELECT CASE WHEN bool_and(ch.reltuples >= 0)
                         AND NOT (sum(ch.reltuples) = 0 AND bool_and(ch.relpages = 0))
                       THEN sum(ch.reltuples)::float8
                  END
           FROM pg_catalog.pg_inherits i
           JOIN pg_catalog.pg_class ch ON ch.oid = i.inhrelid
           WHERE i.inhparent = c.oid)
         WHEN c.reltuples = 0 AND c.relpages = 0 THEN NULL
         ELSE c.reltuples::float8
       END AS row_estimate
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
  AND n.nspname <> 'information_schema'
  AND n.nspname NOT LIKE 'pg\\_%'
  AND ($1::text IS NULL OR n.nspname = $1)
ORDER BY n.nspname, c.relname";

/// Lists functions, procedures and window functions.
///
/// `$1` is an optional schema name. Passing `NULL` lists every user schema.
pub const LIST_ROUTINES: &str = "\
SELECT n.nspname AS schema_name, p.proname AS routine_name, p.prokind::text AS prokind,
       pg_catalog.pg_get_function_identity_arguments(p.oid) AS arguments,
       pg_catalog.pg_get_function_result(p.oid) AS return_type
FROM pg_catalog.pg_proc p
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
WHERE p.prokind IN ('f','p','w')
  AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%'
  AND ($1::text IS NULL OR n.nspname = $1)
  AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d
                  WHERE d.classid = 'pg_catalog.pg_proc'::regclass
                    AND d.objid = p.oid AND d.deptype = 'e')
ORDER BY n.nspname, p.proname, arguments";

/// Returns the `CREATE` definition of one PostgreSQL routine by exact overload match.
///
/// `$1` is the schema name, `$2` the routine name and `$3` the identity arguments.
pub const ROUTINE_DEFINITION: &str = "\
SELECT pg_catalog.pg_get_functiondef(p.oid) AS definition
FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
WHERE n.nspname = $1 AND p.proname = $2 AND p.prokind IN ('f','p','w')
  AND pg_catalog.pg_get_function_identity_arguments(p.oid) = $3";

/// Lists user sequences without querying the permission-filtering `pg_sequences` view.
///
/// `$1` is an optional schema name. Passing `NULL` lists every user schema.
pub const LIST_SEQUENCES: &str = "\
SELECT n.nspname AS schema_name, c.relname AS sequence_name,
       pg_catalog.format_type(s.seqtypid, NULL) AS data_type,
       s.seqstart::text AS start_value, s.seqincrement::text AS increment
FROM pg_catalog.pg_sequence s
JOIN pg_catalog.pg_class c ON c.oid = s.seqrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%'
  AND ($1::text IS NULL OR n.nspname = $1)
  AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d
                  WHERE d.classid = 'pg_catalog.pg_class'::regclass
                    AND d.objid = c.oid AND d.deptype IN ('i','e'))
ORDER BY n.nspname, c.relname";

/// Lists PostgreSQL roles with attributes, expiry and system/current-user flags.
///
/// `$1` is an optional role name. Passing `NULL` lists every role. Password hashes are never
/// selected; only the public `pg_roles` view and the `pg_authid` catalog comment are used.
pub const LIST_ROLES: &str = "\
SELECT r.rolname::text AS role_name,
       shobj_description(r.oid, 'pg_authid') AS comment,
       r.rolcanlogin AS can_login,
       r.rolsuper AS superuser,
       r.rolcreatedb AS create_db,
       r.rolcreaterole AS create_role,
       r.rolinherit AS inherit,
       r.rolreplication AS replication,
       r.rolbypassrls AS bypass_rls,
       r.rolconnlimit AS connection_limit,
       CASE
         WHEN r.rolvaliduntil IS NULL THEN NULL
         WHEN NOT isfinite(r.rolvaliduntil) THEN NULL
         ELSE to_char(r.rolvaliduntil AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')
       END AS valid_until,
       (r.rolname LIKE 'pg\\_%') AS is_system,
       (r.rolname = current_user) AS is_current_user
FROM pg_catalog.pg_roles AS r
WHERE ($1::text IS NULL OR r.rolname = $1)
ORDER BY r.rolname";

/// Lists PostgreSQL tablespaces without ever calling `pg_tablespace_size`.
pub const LIST_TABLESPACES: &str = "\
SELECT t.spcname::text AS tablespace_name,
       pg_get_userbyid(t.spcowner)::text AS owner,
       NULLIF(pg_tablespace_location(t.oid), '') AS location,
       shobj_description(t.oid, 'pg_tablespace') AS comment
FROM pg_catalog.pg_tablespace AS t
ORDER BY t.spcname";

/// Lists direct role memberships of one role.
///
/// `$1` is the role name.
pub const ROLE_MEMBERSHIPS: &str = "\
SELECT DISTINCT g.rolname::text AS role_name
FROM pg_catalog.pg_auth_members AS m
JOIN pg_catalog.pg_roles AS g ON g.oid = m.roleid
JOIN pg_catalog.pg_roles AS member ON member.oid = m.member
WHERE member.rolname = $1
ORDER BY g.rolname";

/// Returns the numeric server version (`server_version_num`) as `int4`.
pub const SERVER_VERSION_NUM: &str = "\
SELECT current_setting('server_version_num')::int4 AS server_version";

/// Lists the effective grants of one role across tables, sequences, schemas and databases.
///
/// `$1` is the role name. Direct ACL grants are reported with a NULL `locked_by`; privileges
/// inherited through PUBLIC or role membership carry the granting role name in `locked_by`;
/// privileges derived from object ownership are flagged with `via_ownership`.
pub const ROLE_GRANTS: &str = "\
WITH RECURSIVE target_role AS (
    SELECT oid
    FROM pg_catalog.pg_roles
    WHERE rolname = $1
),
member_roles(role_id) AS (
    SELECT oid FROM target_role
    UNION
    SELECT m.roleid
    FROM pg_catalog.pg_auth_members AS m
    JOIN member_roles AS mr ON mr.role_id = m.member
),
objects AS (
    SELECT 'table'::text AS target_kind,
           n.nspname::text AS schema_name,
           c.relname::text AS object_name,
           current_database()::text AS database_name,
           c.relowner AS owner_oid,
           COALESCE(c.relacl, pg_catalog.acldefault('r', c.relowner)) AS acl
    FROM pg_catalog.pg_class AS c
    JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f')
      AND n.nspname <> 'information_schema'
      AND n.nspname NOT LIKE 'pg\\_%'
    UNION ALL
    SELECT 'sequence'::text,
           n.nspname::text,
           c.relname::text,
           current_database()::text,
           c.relowner,
           COALESCE(c.relacl, pg_catalog.acldefault('s', c.relowner))
    FROM pg_catalog.pg_class AS c
    JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
    WHERE c.relkind = 'S'
      AND n.nspname <> 'information_schema'
      AND n.nspname NOT LIKE 'pg\\_%'
    UNION ALL
    SELECT 'schema'::text,
           n.nspname::text,
           NULL::text,
           current_database()::text,
           n.nspowner,
           COALESCE(n.nspacl, pg_catalog.acldefault('n', n.nspowner))
    FROM pg_catalog.pg_namespace AS n
    WHERE n.nspname <> 'information_schema'
      AND n.nspname NOT LIKE 'pg\\_%'
    UNION ALL
    SELECT 'database'::text,
           NULL::text,
           NULL::text,
           d.datname::text,
           d.datdba,
           COALESCE(d.datacl, pg_catalog.acldefault('d', d.datdba))
    FROM pg_catalog.pg_database AS d
    WHERE d.datallowconn
      AND NOT d.datistemplate
),
exploded AS (
    SELECT o.target_kind,
           o.schema_name,
           o.object_name,
           o.database_name,
           o.owner_oid,
           a.grantee,
           a.privilege_type,
           a.is_grantable
    FROM objects AS o
    CROSS JOIN LATERAL pg_catalog.aclexplode(o.acl) AS a
),
matches AS (
    SELECT e.target_kind,
           e.schema_name,
           e.object_name,
           e.database_name,
           e.privilege_type,
           e.is_grantable AS grantable,
           (e.grantee = e.owner_oid) AS via_ownership,
           CASE
             WHEN e.grantee = r.oid THEN NULL
             WHEN e.grantee = 0 THEN 'PUBLIC'
             ELSE grantee_role.rolname::text
           END AS locked_by,
           CASE
             WHEN e.grantee = r.oid AND e.grantee = e.owner_oid THEN 0
             WHEN e.grantee = r.oid THEN 1
             WHEN e.grantee = e.owner_oid THEN 2
             WHEN e.grantee = 0 THEN 3
             ELSE 4
           END AS priority
    FROM exploded AS e
    CROSS JOIN target_role AS r
    LEFT JOIN pg_catalog.pg_roles AS grantee_role ON grantee_role.oid = e.grantee
    WHERE e.grantee = r.oid
       OR e.grantee = 0
       OR e.grantee IN (SELECT role_id FROM member_roles)
)
SELECT target_kind,
       schema_name,
       object_name,
       database_name,
       privilege_type,
       grantable,
       via_ownership,
       locked_by
FROM (
    SELECT DISTINCT ON (target_kind, schema_name, object_name, database_name, privilege_type)
           target_kind,
           schema_name,
           object_name,
           database_name,
           privilege_type,
           grantable,
           via_ownership,
           locked_by,
           priority
    FROM matches
    ORDER BY target_kind, schema_name, object_name, database_name, privilege_type, priority, grantable DESC
) AS selected
ORDER BY target_kind, schema_name, object_name, database_name, privilege_type";

/// Lists triggers declared directly on a relation.
///
/// `$1` is the relation `pg_class` OID. Internal constraint triggers are excluded.
pub const OBJECT_TRIGGERS: &str = "\
SELECT t.tgname::text AS trigger_name, t.tgtype AS tgtype, (t.tgenabled <> 'D') AS enabled
FROM pg_catalog.pg_trigger t
WHERE t.tgrelid = $1 AND NOT t.tgisinternal
ORDER BY t.tgname";

/// Describes the user columns of a relation.
///
/// `$1` is an optional schema name (defaults to `current_schema()`) and `$2` is the relation name.
pub const DESCRIBE_TABLE: &str = "\
SELECT a.attname AS column_name,
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name,
       NOT a.attnotnull AS nullable
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE a.attnum > 0
  AND NOT a.attisdropped
  AND n.nspname = COALESCE($1::text, pg_catalog.current_schema())
  AND c.relname = $2
ORDER BY a.attnum";

/// Loads relation, column and primary-key metadata for inline editing.
///
/// `$1` is the relation OID reported by the server's result column metadata.
pub const EDIT_TABLE: &str = "\
SELECT c.relkind::text AS relkind,
       n.nspname AS schema_name,
       c.relname AS table_name,
       a.attnum AS attnum,
       a.attname AS attname,
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name,
       a.attnotnull AS not_null,
       t.typtype::text AS typtype,
       t.typname AS typname,
       t.typelem AS typelem,
       COALESCE(to_jsonb(a)->>'attgenerated', '') AS generated,
       COALESCE(a.attidentity::text, '') AS identity,
       COALESCE(EXISTS (
           SELECT 1
           FROM pg_catalog.pg_index AS i
           WHERE i.indrelid = c.oid
             AND i.indisprimary
             AND a.attnum = ANY(i.indkey)
       ), false) AS is_primary_key
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_attribute AS a
       ON a.attrelid = c.oid
      AND a.attnum > 0
      AND NOT a.attisdropped
LEFT JOIN pg_catalog.pg_type AS t ON t.oid = a.atttypid
WHERE c.oid = $1
ORDER BY a.attnum";

/// Resolves a quoted object name to its `pg_class` OID.
///
/// `$1` is the qualified, quoted object name. Returns a single row with a NULL OID when the
/// object does not exist.
pub const RESOLVE_OBJECT: &str = "\
SELECT pg_catalog.to_regclass($1)::oid AS oid";

/// Loads the header metadata of an object by OID.
///
/// `$1` is the `pg_class` OID.
pub const OBJECT_HEADER: &str = "\
SELECT n.nspname AS schema_name,
       c.relname AS object_name,
       c.relkind::text AS relkind,
       c.reltuples::float8 AS reltuples
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
WHERE c.oid = $1";

/// Loads the user columns of an object by OID.
///
/// `$1` is the `pg_class` OID.
pub const OBJECT_COLUMNS: &str = "\
SELECT a.attname AS column_name,
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name,
       NOT a.attnotnull AS nullable,
       pg_catalog.pg_get_expr(d.adbin, d.adrelid) AS default_expr,
       (a.attidentity::text <> '') AS identity,
       EXISTS (
           SELECT 1
           FROM pg_catalog.pg_constraint AS pk
           WHERE pk.conrelid = a.attrelid
             AND pk.contype = 'p'
             AND a.attnum = ANY(pk.conkey)
       ) AS is_pk
FROM pg_catalog.pg_attribute AS a
LEFT JOIN pg_catalog.pg_attrdef AS d
       ON d.adrelid = a.attrelid
      AND d.adnum = a.attnum
WHERE a.attrelid = $1
  AND a.attnum > 0
  AND NOT a.attisdropped
ORDER BY a.attnum";

/// Loads the indexes of an object by OID, one row per key or included column.
///
/// `$1` is the `pg_class` OID.
pub const OBJECT_INDEXES: &str = "\
SELECT ic.relname AS index_name,
       i.indisunique AS is_unique,
       i.indisprimary AS is_primary,
       k.ord AS ordinal,
       i.indnkeyatts::bigint AS key_count,
       CASE
           WHEN k.attnum = 0
               THEN pg_catalog.pg_get_indexdef(i.indexrelid, k.ord::int, true)
           ELSE a.attname
       END AS column_name
FROM pg_catalog.pg_index AS i
JOIN pg_catalog.pg_class AS ic ON ic.oid = i.indexrelid
CROSS JOIN LATERAL unnest(i.indkey::smallint[]) WITH ORDINALITY AS k(attnum, ord)
LEFT JOIN pg_catalog.pg_attribute AS a
       ON a.attrelid = i.indrelid
      AND a.attnum = k.attnum
WHERE i.indrelid = $1
ORDER BY i.indexrelid, k.ord";

/// Loads outgoing and incoming foreign keys for an object by OID.
///
/// `$1` is the `pg_class` OID. Composite keys are unnested with both column arrays in lockstep
/// so every row carries one aligned referencing/referenced column pair.
pub const OBJECT_FOREIGN_KEYS: &str = "\
SELECT con.conname AS constraint_name,
       sn.nspname AS schema_name,
       sc.relname AS table_name,
       sa.attname AS column_name,
       rn.nspname AS ref_schema,
       rc.relname AS ref_table,
       ra.attname AS ref_column,
       k.ord AS ordinal,
       (con.conrelid <> $1::oid) AS incoming
FROM pg_catalog.pg_constraint AS con
JOIN pg_catalog.pg_class AS sc ON sc.oid = con.conrelid
JOIN pg_catalog.pg_namespace AS sn ON sn.oid = sc.relnamespace
JOIN pg_catalog.pg_class AS rc ON rc.oid = con.confrelid
JOIN pg_catalog.pg_namespace AS rn ON rn.oid = rc.relnamespace
CROSS JOIN LATERAL unnest(con.conkey, con.confkey)
    WITH ORDINALITY AS k(con_attnum, conf_attnum, ord)
JOIN pg_catalog.pg_attribute AS sa
  ON sa.attrelid = con.conrelid
 AND sa.attnum = k.con_attnum
JOIN pg_catalog.pg_attribute AS ra
  ON ra.attrelid = con.confrelid
 AND ra.attnum = k.conf_attnum
WHERE con.contype = 'f'
  AND (con.conrelid = $1 OR con.confrelid = $1)
ORDER BY (con.conrelid <> $1::oid), con.conname, k.ord";

/// Lists up to `MAX_DIAGRAM_TABLES + 1` user tables for a database-wide diagram.
pub const DIAGRAM_TABLES_DATABASE: &str = "\
SELECT c.oid AS oid,
       n.nspname AS schema_name,
       c.relname AS table_name
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p')
  AND NOT c.relispartition
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
ORDER BY n.nspname, c.relname
LIMIT 151";

/// Lists up to `MAX_DIAGRAM_TABLES + 1` user tables in one schema for a diagram.
///
/// `$1` is the schema name.
pub const DIAGRAM_TABLES_SCHEMA: &str = "\
SELECT c.oid AS oid,
       n.nspname AS schema_name,
       c.relname AS table_name
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p')
  AND NOT c.relispartition
  AND n.nspname = $1
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
ORDER BY n.nspname, c.relname
LIMIT 151";

/// Loads a focus table plus its direct 1-hop foreign-key neighbors for a diagram.
///
/// `$1` is the focus table's `pg_class` OID. The focus table is always first so truncation keeps
/// it, while neighbors are ordered deterministically.
pub const DIAGRAM_TABLES_FOCUS: &str = "\
WITH focus AS (
    SELECT c.oid, n.nspname, c.relname
    FROM pg_catalog.pg_class AS c
    JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
    WHERE c.oid = $1
      AND c.relkind IN ('r', 'p')
      AND NOT c.relispartition
),
neighbors AS (
    SELECT DISTINCT nb.oid, nn.nspname, nb.relname
    FROM pg_catalog.pg_constraint AS con
    JOIN pg_catalog.pg_class AS nb
      ON nb.oid = CASE
             WHEN con.conrelid = $1 THEN con.confrelid
             ELSE con.conrelid
         END
    JOIN pg_catalog.pg_namespace AS nn ON nn.oid = nb.relnamespace
    WHERE con.contype = 'f'
      AND con.conparentid = 0
      AND (con.conrelid = $1 OR con.confrelid = $1)
      AND nb.oid <> $1
      AND nb.relkind IN ('r', 'p')
      AND NOT nb.relispartition
      AND nn.nspname NOT IN ('pg_catalog', 'information_schema')
      AND nn.nspname NOT LIKE 'pg_toast%'
)
SELECT oid, schema_name, table_name
FROM (
    SELECT oid, nspname AS schema_name, relname AS table_name, 0 AS priority FROM focus
    UNION ALL
    SELECT oid, nspname AS schema_name, relname AS table_name, 1 AS priority FROM neighbors
) AS combined
ORDER BY priority, schema_name, table_name
LIMIT 151";

/// Loads selected user tables by explicit `(schema, table)` name pairs for a diagram.
///
/// `$1` is an array of schema names and `$2` the aligned array of table names. No
/// `relispartition` filter is applied so explicitly selected partitions are included.
pub const DIAGRAM_TABLES_SELECTED: &str = "\
SELECT c.oid AS oid,
       n.nspname AS schema_name,
       c.relname AS table_name
FROM pg_catalog.pg_class AS c
JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
JOIN unnest($1::text[], $2::text[]) AS selected(schema_name, table_name)
  ON n.nspname = selected.schema_name
 AND c.relname = selected.table_name
WHERE c.relkind IN ('r', 'p')
  AND n.nspname NOT IN ('pg_catalog', 'information_schema')
  AND n.nspname NOT LIKE 'pg_toast%'
ORDER BY n.nspname, c.relname
LIMIT 151";

/// Loads columns (with PK/FK flags) for all diagram tables in one set-based query.
///
/// `$1` is an array of `pg_class` OIDs.
pub const DIAGRAM_COLUMNS: &str = "\
SELECT a.attrelid::oid AS table_oid,
       a.attnum AS ordinal,
       a.attname AS column_name,
       pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name,
       NOT a.attnotnull AS nullable,
       EXISTS (
           SELECT 1
           FROM pg_catalog.pg_constraint AS pk
           WHERE pk.conrelid = a.attrelid
             AND pk.contype = 'p'
             AND a.attnum = ANY(pk.conkey)
       ) AS is_pk,
       EXISTS (
           SELECT 1
           FROM pg_catalog.pg_constraint AS fk
           WHERE fk.conrelid = a.attrelid
             AND fk.contype = 'f'
             AND a.attnum = ANY(fk.conkey)
       ) AS is_fk
FROM pg_catalog.pg_attribute AS a
WHERE a.attrelid = ANY($1::oid[])
  AND a.attnum > 0
  AND NOT a.attisdropped
ORDER BY a.attrelid, a.attnum";

/// Loads every foreign key whose endpoints are both in the diagram table set.
///
/// `$1` is an array of `pg_class` OIDs. One row is returned per column pair, preserving composite
/// key column order.
pub const DIAGRAM_FOREIGN_KEYS: &str = "\
SELECT con.conname AS constraint_name,
       sn.nspname AS schema_name,
       sc.relname AS table_name,
       sa.attname AS column_name,
       rn.nspname AS ref_schema,
       rc.relname AS ref_table,
       ra.attname AS ref_column,
       k.ord AS ordinal
FROM pg_catalog.pg_constraint AS con
JOIN pg_catalog.pg_class AS sc ON sc.oid = con.conrelid
JOIN pg_catalog.pg_namespace AS sn ON sn.oid = sc.relnamespace
JOIN pg_catalog.pg_class AS rc ON rc.oid = con.confrelid
JOIN pg_catalog.pg_namespace AS rn ON rn.oid = rc.relnamespace
CROSS JOIN LATERAL unnest(con.conkey, con.confkey)
    WITH ORDINALITY AS k(con_attnum, conf_attnum, ord)
JOIN pg_catalog.pg_attribute AS sa
  ON sa.attrelid = con.conrelid
 AND sa.attnum = k.con_attnum
JOIN pg_catalog.pg_attribute AS ra
  ON ra.attrelid = con.confrelid
 AND ra.attnum = k.conf_attnum
WHERE con.contype = 'f'
  AND con.conparentid = 0
  AND con.conrelid = ANY($1::oid[])
  AND con.confrelid = ANY($1::oid[])
ORDER BY con.conrelid, con.conname, k.ord";

/// Maps a `pg_class.relkind` character to a human readable relation kind.
pub fn relkind_label(relkind: &str) -> &'static str {
    match relkind {
        "r" => "table",
        "p" => "partitioned table",
        "v" => "view",
        "m" => "materialized view",
        "f" => "foreign table",
        _ => "relation",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_supported_relkind() {
        assert_eq!(relkind_label("r"), "table");
        assert_eq!(relkind_label("p"), "partitioned table");
        assert_eq!(relkind_label("v"), "view");
        assert_eq!(relkind_label("m"), "materialized view");
        assert_eq!(relkind_label("f"), "foreign table");
        assert_eq!(relkind_label("c"), "relation");
        assert_eq!(relkind_label(""), "relation");
    }

    #[test]
    fn catalog_queries_are_parameterized_and_exclude_system_schemas() {
        assert!(LIST_TABLES.contains("$1::text"));
        assert!(LIST_TABLES.contains("NOT LIKE 'pg\\_%'"));
        assert!(LIST_TABLES.contains("'r', 'p', 'v', 'm', 'f'"));
        assert!(LIST_TABLES.contains("row_estimate"));
        assert!(LIST_TABLES.contains("bool_and(ch.relpages = 0)"));
        assert!(!LIST_TABLES.contains("pg_partition_tree"));
        assert!(LIST_ROUTINES.contains("pg_get_function_identity_arguments"));
        assert!(LIST_ROUTINES.contains("deptype = 'e'"));
        assert!(ROUTINE_DEFINITION.contains("pg_get_functiondef"));
        assert!(LIST_SEQUENCES.contains("pg_sequence"));
        assert!(!LIST_SEQUENCES.contains("pg_sequences"));
        assert!(OBJECT_TRIGGERS.contains("NOT t.tgisinternal"));
        assert!(DESCRIBE_TABLE.contains("$1::text"));
        assert!(DESCRIBE_TABLE.contains("$2"));
        assert!(EDIT_TABLE.contains("c.oid = $1"));
        assert!(!EDIT_TABLE.contains("c.oid::bigint"));
        assert!(EDIT_TABLE.contains("pg_index"));
        assert!(EDIT_TABLE.contains("indisprimary"));
        assert!(EDIT_TABLE.contains("attgenerated"));
        assert!(EDIT_TABLE.contains("attidentity"));
        assert!(LIST_DATABASES.contains("NOT datistemplate"));
        assert!(LIST_ROLES.contains("pg_catalog.pg_roles"));
        assert!(LIST_ROLES.contains("shobj_description(r.oid, 'pg_authid')"));
        assert!(LIST_ROLES.contains("isfinite(r.rolvaliduntil)"));
        assert!(LIST_ROLES.contains("$1::text"));
        assert!(LIST_ROLES.contains("LIKE 'pg\\_%'"));
        assert!(!LIST_ROLES.contains("FROM pg_catalog.pg_authid"));
        assert!(!LIST_ROLES.contains("rolpassword"));
        assert!(LIST_TABLESPACES.contains("pg_catalog.pg_tablespace"));
        assert!(LIST_TABLESPACES.contains("pg_get_userbyid"));
        assert!(LIST_TABLESPACES.contains("NULLIF(pg_tablespace_location(t.oid), '')"));
        assert!(!LIST_TABLESPACES.contains("pg_tablespace_size"));
        assert!(ROLE_MEMBERSHIPS.contains("SELECT DISTINCT g.rolname::text"));
        assert!(ROLE_MEMBERSHIPS.contains("pg_catalog.pg_auth_members"));
        assert!(SERVER_VERSION_NUM.contains("current_setting('server_version_num')::int4"));
        assert!(ROLE_GRANTS.contains("aclexplode"));
        assert!(ROLE_GRANTS.contains("acldefault"));
        assert!(ROLE_GRANTS.contains("pg_catalog.pg_namespace"));
        assert!(ROLE_GRANTS.contains("pg_catalog.pg_database"));
        assert!(ROLE_GRANTS.contains("IN ('r', 'p', 'v', 'm', 'f')"));
        assert!(ROLE_GRANTS.contains("c.relkind = 'S'"));
        assert!(ROLE_GRANTS.contains("via_ownership"));
        assert!(ROLE_GRANTS.contains("locked_by"));
        assert!(ROLE_GRANTS.contains("grantable"));
        assert!(ROLE_GRANTS.contains("priority, grantable DESC"));
        assert!(ROLE_GRANTS.contains("$1"));
        assert!(!ROLE_GRANTS.contains("pg_authid"));
        assert!(DIAGRAM_TABLES_DATABASE.contains("NOT c.relispartition"));
        assert!(DIAGRAM_TABLES_SCHEMA.contains("NOT c.relispartition"));
        assert!(DIAGRAM_TABLES_FOCUS.contains("NOT c.relispartition"));
        assert!(DIAGRAM_TABLES_FOCUS.contains("NOT nb.relispartition"));
        assert!(DIAGRAM_TABLES_SELECTED.contains("unnest($1::text[], $2::text[])"));
        assert!(DIAGRAM_TABLES_SELECTED.contains("c.relkind IN ('r', 'p')"));
        assert!(!DIAGRAM_TABLES_SELECTED.contains("relispartition"));
        assert!(DIAGRAM_TABLES_SELECTED.contains("LIMIT 151"));
        assert!(DIAGRAM_FOREIGN_KEYS.contains("conparentid = 0"));
        assert!(OBJECT_COLUMNS.contains("pg_constraint"));
        assert!(OBJECT_COLUMNS.contains("contype = 'p'"));
        assert!(!OBJECT_COLUMNS.contains("pg_index"));
        assert!(DIAGRAM_COLUMNS.contains("pg_constraint"));
        assert!(DIAGRAM_COLUMNS.contains("contype = 'p'"));
        assert!(!DIAGRAM_COLUMNS.contains("pg_index"));
    }
}
