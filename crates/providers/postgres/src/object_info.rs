//! Row mapping helpers for PostgreSQL object inspection.

use std::collections::HashMap;

use kestrel_core::{
    CoreError, CoreResult, ForeignKey, ObjectColumn, ObjectIndex, RoutineKind, RoutineRef,
    SequenceRef, TriggerInfo,
};
use tokio_postgres::Row;

use crate::provider::map_pg_error;

/// Header fields of an inspected object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectHeader {
    pub schema: String,
    pub name: String,
    pub kind: String,
    pub row_estimate: Option<u64>,
}

/// Maps a `pg_class.relkind` character to the object kind shown by the inspector.
pub fn object_kind_label(relkind: &str) -> &'static str {
    match relkind.trim() {
        "r" | "p" => "table",
        "v" => "view",
        "m" => "materialized view",
        "f" => "foreign table",
        "S" => "sequence",
        "i" => "index",
        "I" => "partitioned index",
        "t" => "toast table",
        "c" => "composite type",
        _ => "relation",
    }
}

/// Converts PostgreSQL's `reltuples` estimate to an optional row count.
///
/// PostgreSQL reports negative values such as `-1` when the relation has never been analyzed.
pub fn row_estimate_from_reltuples(reltuples: f64) -> Option<u64> {
    if reltuples >= 0.0 {
        Some(reltuples.round() as u64)
    } else {
        None
    }
}

fn get_string(row: &Row, column: &str) -> CoreResult<String> {
    row.try_get::<_, Option<String>>(column)
        .map_err(map_pg_error)?
        .ok_or_else(|| CoreError::Query(format!("catalog query returned NULL for {column}")))
}

/// Maps one row of `metadata::OBJECT_HEADER`.
pub fn map_header_row(row: &Row) -> CoreResult<ObjectHeader> {
    let schema = get_string(row, "schema_name")?;
    let name = get_string(row, "object_name")?;
    let relkind = get_string(row, "relkind")?;
    let reltuples: f64 = row.try_get("reltuples").map_err(map_pg_error)?;
    Ok(ObjectHeader {
        schema,
        name,
        kind: object_kind_label(&relkind).to_string(),
        row_estimate: row_estimate_from_reltuples(reltuples),
    })
}

/// Maps one row of `metadata::OBJECT_COLUMNS`.
pub fn map_column_row(row: &Row) -> CoreResult<ObjectColumn> {
    let name = get_string(row, "column_name")?;
    let sql_type = get_string(row, "type_name")?;
    let nullable: bool = row.try_get("nullable").map_err(map_pg_error)?;
    let default: Option<String> = row.try_get("default_expr").map_err(map_pg_error)?;
    let identity: bool = row.try_get("identity").map_err(map_pg_error)?;
    let is_pk: bool = row.try_get("is_pk").map_err(map_pg_error)?;
    Ok(ObjectColumn {
        name,
        sql_type,
        nullable,
        default,
        identity,
        is_pk,
    })
}

/// One index column row before grouping by index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexColumnPart {
    pub index_name: String,
    pub unique: bool,
    pub primary: bool,
    pub ordinal: i64,
    pub key_count: i64,
    pub column_name: String,
}

/// Maps one row of `metadata::OBJECT_INDEXES`.
pub fn map_index_part(row: &Row) -> CoreResult<IndexColumnPart> {
    let index_name = get_string(row, "index_name")?;
    let unique: bool = row.try_get("is_unique").map_err(map_pg_error)?;
    let primary: bool = row.try_get("is_primary").map_err(map_pg_error)?;
    let ordinal: i64 = row.try_get("ordinal").map_err(map_pg_error)?;
    let key_count: i64 = row.try_get("key_count").map_err(map_pg_error)?;
    let column_name = get_string(row, "column_name")?;
    Ok(IndexColumnPart {
        index_name,
        unique,
        primary,
        ordinal,
        key_count,
        column_name,
    })
}

/// Groups index column rows into indexes, splitting key columns from `INCLUDE` columns.
pub fn group_index_parts(parts: &[IndexColumnPart]) -> Vec<ObjectIndex> {
    struct Accum {
        unique: bool,
        primary: bool,
        key: Vec<(i64, String)>,
        included: Vec<(i64, String)>,
    }

    let mut order: Vec<String> = Vec::new();
    let mut accum: HashMap<String, Accum> = HashMap::new();

    for part in parts {
        let entry = accum.entry(part.index_name.clone()).or_insert_with(|| {
            order.push(part.index_name.clone());
            Accum {
                unique: part.unique,
                primary: part.primary,
                key: Vec::new(),
                included: Vec::new(),
            }
        });
        if part.ordinal <= part.key_count {
            entry.key.push((part.ordinal, part.column_name.clone()));
        } else {
            entry
                .included
                .push((part.ordinal, part.column_name.clone()));
        }
    }

    order
        .into_iter()
        .filter_map(|name| {
            let mut entry = accum.remove(&name)?;
            entry.key.sort_by_key(|(ordinal, _)| *ordinal);
            entry.included.sort_by_key(|(ordinal, _)| *ordinal);
            Some(ObjectIndex {
                name,
                unique: entry.unique,
                primary: entry.primary,
                columns: entry.key.into_iter().map(|(_, name)| name).collect(),
                included: entry.included.into_iter().map(|(_, name)| name).collect(),
            })
        })
        .collect()
}

/// One foreign-key column pair row before grouping by constraint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyPart {
    pub constraint_name: String,
    pub schema: String,
    pub table: String,
    pub column: String,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_column: String,
    pub ordinal: i64,
    pub incoming: bool,
}

/// Maps one row of `metadata::OBJECT_FOREIGN_KEYS`.
pub fn map_foreign_key_part(row: &Row) -> CoreResult<ForeignKeyPart> {
    let constraint_name = get_string(row, "constraint_name")?;
    let schema = get_string(row, "schema_name")?;
    let table = get_string(row, "table_name")?;
    let column = get_string(row, "column_name")?;
    let ref_schema = get_string(row, "ref_schema")?;
    let ref_table = get_string(row, "ref_table")?;
    let ref_column = get_string(row, "ref_column")?;
    let ordinal: i64 = row.try_get("ordinal").map_err(map_pg_error)?;
    let incoming: bool = row.try_get("incoming").map_err(map_pg_error)?;
    Ok(ForeignKeyPart {
        constraint_name,
        schema,
        table,
        column,
        ref_schema,
        ref_table,
        ref_column,
        ordinal,
        incoming,
    })
}

type ForeignKeyKey = (bool, String, String, String, String, String);

/// Groups foreign-key column pairs into complete constraints, preserving ordinal column order.
///
/// Returns `(outgoing, incoming)`.
pub fn group_foreign_keys(parts: &[ForeignKeyPart]) -> (Vec<ForeignKey>, Vec<ForeignKey>) {
    struct Accum {
        key: ForeignKeyKey,
        columns: Vec<(i64, String, String)>,
    }

    let mut order: Vec<ForeignKeyKey> = Vec::new();
    let mut accum: HashMap<ForeignKeyKey, Accum> = HashMap::new();

    for part in parts {
        let key: ForeignKeyKey = (
            part.incoming,
            part.constraint_name.clone(),
            part.schema.clone(),
            part.table.clone(),
            part.ref_schema.clone(),
            part.ref_table.clone(),
        );
        let entry = accum.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Accum {
                key,
                columns: Vec::new(),
            }
        });
        entry
            .columns
            .push((part.ordinal, part.column.clone(), part.ref_column.clone()));
    }

    let mut outgoing = Vec::new();
    let mut incoming = Vec::new();
    for key in order {
        let Some(mut entry) = accum.remove(&key) else {
            continue;
        };
        entry.columns.sort_by_key(|(ordinal, _, _)| *ordinal);
        let (is_incoming, name, schema, table, ref_schema, ref_table) = entry.key;
        let self_referencing = schema == ref_schema && table == ref_table;
        let foreign_key = ForeignKey {
            name,
            schema,
            table,
            columns: entry
                .columns
                .iter()
                .map(|(_, column, _)| column.clone())
                .collect(),
            ref_schema,
            ref_table,
            ref_columns: entry
                .columns
                .into_iter()
                .map(|(_, _, ref_column)| ref_column)
                .collect(),
        };
        if is_incoming {
            incoming.push(foreign_key);
        } else if self_referencing {
            incoming.push(foreign_key.clone());
            outgoing.push(foreign_key);
        } else {
            outgoing.push(foreign_key);
        }
    }
    (outgoing, incoming)
}

/// Maps one row of `metadata::LIST_ROUTINES`.
pub fn map_routine_row(row: &Row) -> CoreResult<RoutineRef> {
    let schema = get_string(row, "schema_name")?;
    let name = get_string(row, "routine_name")?;
    let prokind = get_string(row, "prokind")?;
    let arguments: Option<String> = row.try_get("arguments").map_err(map_pg_error)?;
    let return_type: Option<String> = row.try_get("return_type").map_err(map_pg_error)?;
    let kind = if prokind.trim() == "p" {
        RoutineKind::Procedure
    } else {
        RoutineKind::Function
    };
    Ok(RoutineRef {
        schema: Some(schema),
        name,
        kind,
        arguments: Some(arguments.unwrap_or_default()),
        return_type,
    })
}

/// Maps one row of `metadata::LIST_SEQUENCES`.
pub fn map_sequence_row(row: &Row) -> CoreResult<SequenceRef> {
    let schema = get_string(row, "schema_name")?;
    let name = get_string(row, "sequence_name")?;
    let data_type = get_string(row, "data_type")?;
    let start_value: Option<String> = row.try_get("start_value").map_err(map_pg_error)?;
    let increment: Option<String> = row.try_get("increment").map_err(map_pg_error)?;
    Ok(SequenceRef {
        schema: Some(schema),
        name,
        data_type,
        start_value,
        increment,
        current_value: None,
    })
}

/// Decodes PostgreSQL's `pg_trigger.tgtype` bitmask into timing and event labels.
pub fn trigger_info(name: String, tgtype: i16, enabled: bool) -> TriggerInfo {
    let timing = if tgtype & 2 != 0 {
        "BEFORE"
    } else if tgtype & 64 != 0 {
        "INSTEAD OF"
    } else {
        "AFTER"
    };
    let mut events = Vec::new();
    for (bit, label) in [
        (4, "INSERT"),
        (8, "DELETE"),
        (16, "UPDATE"),
        (32, "TRUNCATE"),
    ] {
        if tgtype & bit != 0 {
            events.push(label.to_string());
        }
    }
    TriggerInfo {
        name,
        timing: timing.to_string(),
        events,
        enabled,
    }
}

/// Maps one row of `metadata::OBJECT_TRIGGERS`.
pub fn map_trigger_row(row: &Row) -> CoreResult<TriggerInfo> {
    let name = get_string(row, "trigger_name")?;
    let tgtype: i16 = row.try_get("tgtype").map_err(map_pg_error)?;
    let enabled: bool = row.try_get("enabled").map_err(map_pg_error)?;
    Ok(trigger_info(name, tgtype, enabled))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fk_part(ordinal: i64, column: &str, ref_column: &str, incoming: bool) -> ForeignKeyPart {
        ForeignKeyPart {
            constraint_name: if incoming {
                "fk_child_parent"
            } else {
                "fk_parent_org"
            }
            .to_string(),
            schema: "public".to_string(),
            table: if incoming {
                "children".to_string()
            } else {
                "parents".to_string()
            },
            column: column.to_string(),
            ref_schema: "public".to_string(),
            ref_table: if incoming {
                "parents".to_string()
            } else {
                "orgs".to_string()
            },
            ref_column: ref_column.to_string(),
            ordinal,
            incoming,
        }
    }

    #[test]
    fn decodes_trigger_timing_and_event_bits() {
        // BEFORE INSERT OR UPDATE, enabled
        let trigger = trigger_info("trg_audit".to_string(), 2 | 4 | 16, true);
        assert_eq!(trigger.name, "trg_audit");
        assert_eq!(trigger.timing, "BEFORE");
        assert_eq!(trigger.events, vec!["INSERT", "UPDATE"]);
        assert!(trigger.enabled);

        // AFTER DELETE OR TRUNCATE, disabled
        let trigger = trigger_info("trg_cleanup".to_string(), 8 | 32, false);
        assert_eq!(trigger.timing, "AFTER");
        assert_eq!(trigger.events, vec!["DELETE", "TRUNCATE"]);
        assert!(!trigger.enabled);

        // INSTEAD OF INSERT on a view
        let trigger = trigger_info("trg_view".to_string(), 64 | 4, true);
        assert_eq!(trigger.timing, "INSTEAD OF");
        assert_eq!(trigger.events, vec!["INSERT"]);

        let empty = trigger_info("trg_none".to_string(), 1, true);
        assert_eq!(empty.timing, "AFTER");
        assert!(empty.events.is_empty());
    }

    #[test]
    fn maps_relkind_and_row_estimate() {
        assert_eq!(object_kind_label("r"), "table");
        assert_eq!(object_kind_label("p"), "table");
        assert_eq!(object_kind_label("v"), "view");
        assert_eq!(object_kind_label("m"), "materialized view");
        assert_eq!(object_kind_label("f"), "foreign table");
        assert_eq!(object_kind_label("x"), "relation");

        assert_eq!(row_estimate_from_reltuples(12.6), Some(13));
        assert_eq!(row_estimate_from_reltuples(0.0), Some(0));
        assert_eq!(row_estimate_from_reltuples(-1.0), None);
        assert_eq!(row_estimate_from_reltuples(f64::NAN), None);
    }

    #[test]
    fn groups_composite_foreign_key_columns_in_ordinal_order() {
        let mut parts = vec![
            fk_part(2, "parent_id", "id", true),
            fk_part(1, "org_id", "org_id", true),
            fk_part(1, "org_id", "id", false),
        ];
        // Add a second outgoing constraint and make sure grouping does not merge constraints.
        let mut other = fk_part(1, "owner_id", "id", false);
        other.constraint_name = "fk_parent_owner".to_string();
        parts.push(other);

        let (outgoing, incoming) = group_foreign_keys(&parts);
        assert_eq!(outgoing.len(), 2);
        assert_eq!(incoming.len(), 1);

        assert_eq!(outgoing[0].name, "fk_parent_org");
        assert_eq!(outgoing[0].columns, vec!["org_id"]);
        assert_eq!(outgoing[0].ref_columns, vec!["id"]);
        assert_eq!(outgoing[1].name, "fk_parent_owner");
        assert_eq!(outgoing[1].columns, vec!["owner_id"]);

        let referenced_by = &incoming[0];
        assert_eq!(referenced_by.name, "fk_child_parent");
        assert_eq!(referenced_by.schema, "public");
        assert_eq!(referenced_by.table, "children");
        assert_eq!(referenced_by.columns, vec!["org_id", "parent_id"]);
        assert_eq!(referenced_by.ref_schema, "public");
        assert_eq!(referenced_by.ref_table, "parents");
        assert_eq!(referenced_by.ref_columns, vec!["org_id", "id"]);
    }

    #[test]
    fn self_referencing_foreign_key_appears_in_both_directions() {
        let mut part = fk_part(1, "manager_id", "id", false);
        part.constraint_name = "fk_employees_manager".to_string();
        part.schema = "public".to_string();
        part.table = "employees".to_string();
        part.ref_schema = "public".to_string();
        part.ref_table = "employees".to_string();

        let (outgoing, incoming) = group_foreign_keys(&[part]);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(incoming.len(), 1);
        assert_eq!(outgoing[0].name, "fk_employees_manager");
        assert_eq!(incoming[0].name, "fk_employees_manager");
        assert_eq!(outgoing[0].table, "employees");
        assert_eq!(outgoing[0].ref_table, "employees");
        assert_eq!(outgoing[0].columns, vec!["manager_id"]);
        assert_eq!(outgoing[0].ref_columns, vec!["id"]);
        assert_eq!(incoming[0].columns, outgoing[0].columns);
        assert_eq!(incoming[0].ref_columns, outgoing[0].ref_columns);
    }

    #[test]
    fn groups_index_key_and_included_columns() {
        let parts = vec![
            IndexColumnPart {
                index_name: "idx_users".to_string(),
                unique: false,
                primary: false,
                ordinal: 1,
                key_count: 1,
                column_name: "org_id".to_string(),
            },
            IndexColumnPart {
                index_name: "idx_users".to_string(),
                unique: false,
                primary: false,
                ordinal: 2,
                key_count: 1,
                column_name: "email".to_string(),
            },
        ];
        let indexes = group_index_parts(&parts);
        assert_eq!(indexes.len(), 1);
        assert_eq!(indexes[0].columns, vec!["org_id"]);
        assert_eq!(indexes[0].included, vec!["email"]);
        assert!(!indexes[0].unique);
    }
}
