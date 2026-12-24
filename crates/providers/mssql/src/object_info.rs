//! Row mapping and type-formatting helpers for MSSQL object inspection.

use std::collections::HashMap;

use kestrel_core::{
    CoreError, CoreResult, ForeignKey, ObjectColumn, ObjectIndex, RoutineKind, RoutineRef,
    SequenceRef, TriggerInfo,
};
use tiberius::Row;

use crate::conn::map_tiberius_error;

/// Header fields of an inspected object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectHeader {
    pub schema: String,
    pub name: String,
    pub kind: String,
}

/// Formats a SQL Server type from `sys.types.name` and `sys.columns` length/precision/scale.
pub fn format_mssql_type(type_name: &str, max_length: i32, precision: i32, scale: i32) -> String {
    let trimmed = type_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "nchar" | "nvarchar" => {
            if max_length == -1 {
                format!("{lower}(max)")
            } else {
                format!("{lower}({})", max_length / 2)
            }
        }
        "char" | "varchar" | "binary" | "varbinary" => {
            if max_length == -1 {
                format!("{lower}(max)")
            } else {
                format!("{lower}({max_length})")
            }
        }
        "decimal" | "numeric" => format!("{lower}({precision},{scale})"),
        "datetime2" | "datetimeoffset" | "time" => {
            if scale == 7 {
                lower
            } else {
                format!("{lower}({scale})")
            }
        }
        _ => trimmed.to_string(),
    }
}

/// Maps `sys.objects.type` / `type_desc` to the friendly object kind label.
pub fn object_kind_label(object_type: &str, type_desc: &str) -> String {
    let desc = type_desc.trim().to_ascii_uppercase();
    let kind = match desc.as_str() {
        "USER_TABLE" => "table",
        "VIEW" => "view",
        "SQL_STORED_PROCEDURE" | "CLR_STORED_PROCEDURE" | "EXTENDED_STORED_PROCEDURE" => {
            "stored procedure"
        }
        "SQL_SCALAR_FUNCTION"
        | "SQL_INLINE_TABLE_VALUED_FUNCTION"
        | "SQL_TABLE_VALUED_FUNCTION"
        | "CLR_SCALAR_FUNCTION"
        | "CLR_TABLE_VALUED_FUNCTION"
        | "AGGREGATE_FUNCTION" => "function",
        "SQL_TRIGGER" | "CLR_TRIGGER" => "trigger",
        "SYNONYM" => "synonym",
        "SEQUENCE_OBJECT" => "sequence",
        "PRIMARY_KEY_CONSTRAINT" => "primary key",
        "FOREIGN_KEY_CONSTRAINT" => "foreign key",
        "UNIQUE_CONSTRAINT" => "unique constraint",
        "CHECK_CONSTRAINT" => "check constraint",
        "DEFAULT_CONSTRAINT" => "default constraint",
        _ => match object_type.trim() {
            "U" => "table",
            "V" => "view",
            "P" => "stored procedure",
            "FN" | "IF" | "TF" | "FS" | "FT" => "function",
            "TR" => "trigger",
            "SN" => "synonym",
            "SO" => "sequence",
            _ => "object",
        },
    };
    kind.to_string()
}

fn get_opt_string(row: &Row, column: &str) -> CoreResult<Option<String>> {
    let value: Option<&str> = row.try_get(column).map_err(map_tiberius_error)?;
    Ok(value.map(str::to_string))
}

fn require_string(row: &Row, column: &str) -> CoreResult<String> {
    get_opt_string(row, column)?
        .ok_or_else(|| CoreError::Query(format!("catalog query returned NULL for {column}")))
}

fn get_opt_i32(row: &Row, column: &str) -> CoreResult<Option<i32>> {
    let value: Option<i32> = row.try_get(column).map_err(map_tiberius_error)?;
    Ok(value)
}

fn get_opt_bool(row: &Row, column: &str) -> CoreResult<Option<bool>> {
    let value: Option<bool> = row.try_get(column).map_err(map_tiberius_error)?;
    Ok(value)
}

/// Maps one row of `metadata::OBJECT_HEADER`.
pub fn map_header_row(row: &Row) -> CoreResult<ObjectHeader> {
    let schema = require_string(row, "schema_name")?;
    let name = require_string(row, "object_name")?;
    let object_type = get_opt_string(row, "object_type")?.unwrap_or_default();
    let type_desc = get_opt_string(row, "type_desc")?.unwrap_or_default();
    Ok(ObjectHeader {
        schema,
        name,
        kind: object_kind_label(&object_type, &type_desc),
    })
}

/// Maps one row of `metadata::OBJECT_COLUMNS`.
pub fn map_column_row(row: &Row) -> CoreResult<ObjectColumn> {
    let name = require_string(row, "column_name")?;
    let type_name = require_string(row, "type_name")?;
    let max_length = get_opt_i32(row, "max_length")?.unwrap_or(0);
    let precision = get_opt_i32(row, "precision")?.unwrap_or(0);
    let scale = get_opt_i32(row, "scale")?.unwrap_or(0);
    let nullable = get_opt_bool(row, "is_nullable")?.unwrap_or(true);
    let default = get_opt_string(row, "default_definition")?;
    let identity = get_opt_bool(row, "is_identity")?.unwrap_or(false);
    let is_pk = get_opt_bool(row, "is_pk")?.unwrap_or(false);
    Ok(ObjectColumn {
        name,
        sql_type: format_mssql_type(&type_name, max_length, precision, scale),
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
    pub included: bool,
    pub key_ordinal: i32,
    pub index_column_id: i32,
    pub column_name: String,
}

/// Maps one row of `metadata::OBJECT_INDEXES`.
pub fn map_index_part(row: &Row) -> CoreResult<IndexColumnPart> {
    let index_name = require_string(row, "index_name")?;
    let unique = get_opt_bool(row, "is_unique")?.unwrap_or(false);
    let primary = get_opt_bool(row, "is_primary_key")?.unwrap_or(false);
    let included = get_opt_bool(row, "is_included_column")?.unwrap_or(false);
    let key_ordinal = get_opt_i32(row, "key_ordinal")?.unwrap_or(0);
    let index_column_id = get_opt_i32(row, "index_column_id")?.unwrap_or(0);
    let column_name = require_string(row, "column_name")?;
    Ok(IndexColumnPart {
        index_name,
        unique,
        primary,
        included,
        key_ordinal,
        index_column_id,
        column_name,
    })
}

/// Groups index column rows into indexes, splitting key columns from included columns.
pub fn group_index_parts(parts: &[IndexColumnPart]) -> Vec<ObjectIndex> {
    struct Accum {
        unique: bool,
        primary: bool,
        key: Vec<(i32, i32, String)>,
        included: Vec<(i32, String)>,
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
        if part.included {
            entry
                .included
                .push((part.index_column_id, part.column_name.clone()));
        } else {
            entry.key.push((
                part.key_ordinal,
                part.index_column_id,
                part.column_name.clone(),
            ));
        }
    }

    order
        .into_iter()
        .filter_map(|name| {
            let mut entry = accum.remove(&name)?;
            entry.key.sort_by_key(|(key_ordinal, index_column_id, _)| {
                (
                    if *key_ordinal > 0 {
                        *key_ordinal
                    } else {
                        *index_column_id
                    },
                    *index_column_id,
                )
            });
            entry
                .included
                .sort_by_key(|(index_column_id, _)| *index_column_id);
            Some(ObjectIndex {
                name,
                unique: entry.unique,
                primary: entry.primary,
                columns: entry.key.into_iter().map(|(_, _, name)| name).collect(),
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
    pub ordinal: i32,
    pub incoming: bool,
}

/// Maps one row of `metadata::OBJECT_FOREIGN_KEYS`.
pub fn map_foreign_key_part(row: &Row) -> CoreResult<ForeignKeyPart> {
    let constraint_name = require_string(row, "constraint_name")?;
    let schema = require_string(row, "schema_name")?;
    let table = require_string(row, "table_name")?;
    let column = require_string(row, "column_name")?;
    let ref_schema = require_string(row, "ref_schema")?;
    let ref_table = require_string(row, "ref_table")?;
    let ref_column = require_string(row, "ref_column")?;
    let ordinal = get_opt_i32(row, "ordinal")?.unwrap_or(0);
    let incoming = get_opt_bool(row, "incoming")?.unwrap_or(false);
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
        columns: Vec<(i32, String, String)>,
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

/// Maps one row of the row-count fallback query.
pub fn map_row_count(row: &Row) -> CoreResult<Option<u64>> {
    let value: Option<i64> = row.try_get("row_count").map_err(map_tiberius_error)?;
    Ok(value.and_then(|count| u64::try_from(count).ok()))
}

/// Maps one row of `metadata::LIST_ROUTINES`.
pub fn map_routine_row(row: &Row) -> CoreResult<RoutineRef> {
    let schema = require_string(row, "schema_name")?;
    let name = require_string(row, "routine_name")?;
    let object_type = require_string(row, "object_type")?;
    let kind = match object_type.trim() {
        "P" | "PC" => RoutineKind::Procedure,
        _ => RoutineKind::Function,
    };
    Ok(RoutineRef {
        schema: Some(schema),
        name,
        kind,
        arguments: None,
        return_type: None,
    })
}

/// Maps one row of `metadata::LIST_SEQUENCES`.
pub fn map_sequence_row(row: &Row) -> CoreResult<SequenceRef> {
    let schema = require_string(row, "schema_name")?;
    let name = require_string(row, "sequence_name")?;
    let data_type = require_string(row, "data_type")?;
    let start_value = get_opt_string(row, "start_value")?;
    let increment = get_opt_string(row, "increment")?;
    let current_value = get_opt_string(row, "current_value")?;
    Ok(SequenceRef {
        schema: Some(schema),
        name,
        data_type,
        start_value,
        increment,
        current_value,
    })
}

/// Formats a routine name for error messages.
pub fn routine_display(routine: &RoutineRef) -> String {
    match routine.schema.as_deref() {
        Some(schema) if !schema.trim().is_empty() => format!("{schema}.{}", routine.name),
        _ => routine.name.clone(),
    }
}

/// Builds the specific error for a routine whose definition SQL Server would not return.
pub fn missing_routine_definition_error(
    routine: &RoutineRef,
    object_type: &str,
    is_encrypted: Option<i32>,
) -> CoreError {
    let display = routine_display(routine);
    if is_encrypted == Some(1) {
        CoreError::Query(format!(
            "Routine definition is encrypted and cannot be opened: {display}"
        ))
    } else if matches!(object_type.trim(), "PC" | "FS" | "FT") {
        CoreError::Query(format!(
            "CLR routine has no T-SQL source definition: {display}"
        ))
    } else {
        CoreError::Query(format!(
            "Routine definition unavailable; VIEW DEFINITION permission is required: {display}"
        ))
    }
}

/// One trigger row before grouping by trigger name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerRow {
    pub trigger_name: String,
    pub is_instead_of_trigger: bool,
    pub is_disabled: bool,
    pub event_name: Option<String>,
}

/// Maps one row of `metadata::OBJECT_TRIGGERS`.
pub fn map_trigger_row(row: &Row) -> CoreResult<TriggerRow> {
    let trigger_name = require_string(row, "trigger_name")?;
    let is_instead_of_trigger = get_opt_bool(row, "is_instead_of_trigger")?.unwrap_or(false);
    let is_disabled = get_opt_bool(row, "is_disabled")?.unwrap_or(false);
    let event_name = get_opt_string(row, "event_name")?;
    Ok(TriggerRow {
        trigger_name,
        is_instead_of_trigger,
        is_disabled,
        event_name,
    })
}

/// Groups trigger event rows by trigger name, preserving first-seen order.
pub fn group_trigger_rows(rows: &[TriggerRow]) -> Vec<TriggerInfo> {
    struct Accum {
        is_instead_of_trigger: bool,
        is_disabled: bool,
        events: Vec<String>,
    }

    let mut order: Vec<String> = Vec::new();
    let mut accum: HashMap<String, Accum> = HashMap::new();
    for row in rows {
        let entry = accum.entry(row.trigger_name.clone()).or_insert_with(|| {
            order.push(row.trigger_name.clone());
            Accum {
                is_instead_of_trigger: row.is_instead_of_trigger,
                is_disabled: row.is_disabled,
                events: Vec::new(),
            }
        });
        if let Some(event) = row.event_name.as_deref().map(str::trim)
            && !event.is_empty()
            && !entry.events.iter().any(|existing| existing == event)
        {
            entry.events.push(event.to_string());
        }
    }

    order
        .into_iter()
        .filter_map(|name| {
            let entry = accum.remove(&name)?;
            Some(TriggerInfo {
                name,
                timing: if entry.is_instead_of_trigger {
                    "INSTEAD OF".to_string()
                } else {
                    "AFTER".to_string()
                },
                events: entry.events,
                enabled: !entry.is_disabled,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_missing_routine_definition_errors() {
        let routine = RoutineRef {
            schema: Some("dbo".to_string()),
            name: "p_report".to_string(),
            kind: RoutineKind::Procedure,
            arguments: None,
            return_type: None,
        };

        let encrypted = missing_routine_definition_error(&routine, "P", Some(1));
        assert!(matches!(encrypted, CoreError::Query(_)));
        assert!(encrypted.to_string().contains("definition is encrypted"));

        for object_type in ["PC", "FS", "FT"] {
            let clr = missing_routine_definition_error(&routine, object_type, Some(0));
            assert!(matches!(clr, CoreError::Query(_)));
            assert!(clr.to_string().contains("CLR routine has no T-SQL source"));
        }

        let permission = missing_routine_definition_error(&routine, "P", None);
        assert!(matches!(permission, CoreError::Query(_)));
        assert!(
            permission
                .to_string()
                .contains("VIEW DEFINITION permission is required")
        );
    }

    #[test]
    fn groups_trigger_rows_by_name_with_unique_events() {
        let rows = vec![
            TriggerRow {
                trigger_name: "trg_orders_audit".to_string(),
                is_instead_of_trigger: false,
                is_disabled: false,
                event_name: Some("UPDATE".to_string()),
            },
            TriggerRow {
                trigger_name: "trg_orders_audit".to_string(),
                is_instead_of_trigger: false,
                is_disabled: false,
                event_name: Some("INSERT".to_string()),
            },
            TriggerRow {
                trigger_name: "trg_orders_audit".to_string(),
                is_instead_of_trigger: false,
                is_disabled: false,
                event_name: Some("INSERT".to_string()),
            },
            TriggerRow {
                trigger_name: "trg_view_write".to_string(),
                is_instead_of_trigger: true,
                is_disabled: true,
                event_name: Some(" ".to_string()),
            },
        ];

        let triggers = group_trigger_rows(&rows);
        assert_eq!(triggers.len(), 2);
        assert_eq!(triggers[0].name, "trg_orders_audit");
        assert_eq!(triggers[0].timing, "AFTER");
        assert_eq!(triggers[0].events, vec!["UPDATE", "INSERT"]);
        assert!(triggers[0].enabled);
        assert_eq!(triggers[1].name, "trg_view_write");
        assert_eq!(triggers[1].timing, "INSTEAD OF");
        assert!(triggers[1].events.is_empty());
        assert!(!triggers[1].enabled);
    }

    #[test]
    fn formats_common_mssql_types() {
        assert_eq!(format_mssql_type("nvarchar", 100, 0, 0), "nvarchar(50)");
        assert_eq!(format_mssql_type("nvarchar", -1, 0, 0), "nvarchar(max)");
        assert_eq!(format_mssql_type("nchar", 20, 0, 0), "nchar(10)");
        assert_eq!(format_mssql_type("varchar", 20, 0, 0), "varchar(20)");
        assert_eq!(format_mssql_type("varchar", -1, 0, 0), "varchar(max)");
        assert_eq!(format_mssql_type("char", 10, 0, 0), "char(10)");
        assert_eq!(format_mssql_type("varbinary", -1, 0, 0), "varbinary(max)");
        assert_eq!(format_mssql_type("decimal", 9, 18, 2), "decimal(18,2)");
        assert_eq!(format_mssql_type("numeric", 9, 10, 4), "numeric(10,4)");
        assert_eq!(format_mssql_type("int", 4, 10, 0), "int");
        assert_eq!(
            format_mssql_type("uniqueidentifier", 16, 0, 0),
            "uniqueidentifier"
        );
        assert_eq!(format_mssql_type("datetime2", 8, 27, 7), "datetime2");
        assert_eq!(format_mssql_type("datetime2", 7, 27, 3), "datetime2(3)");
        assert_eq!(format_mssql_type("time", 5, 16, 0), "time(0)");
    }

    #[test]
    fn maps_object_type_desc_to_kind() {
        assert_eq!(object_kind_label("U", "USER_TABLE"), "table");
        assert_eq!(object_kind_label("V", "VIEW"), "view");
        assert_eq!(
            object_kind_label("P", "SQL_STORED_PROCEDURE"),
            "stored procedure"
        );
        assert_eq!(object_kind_label("FN", "SQL_SCALAR_FUNCTION"), "function");
        assert_eq!(object_kind_label("U", ""), "table");
        assert_eq!(object_kind_label("", ""), "object");
    }

    fn fk_part(ordinal: i32, column: &str, ref_column: &str, incoming: bool) -> ForeignKeyPart {
        ForeignKeyPart {
            constraint_name: if incoming {
                "fk_child_parent"
            } else {
                "fk_parent_org"
            }
            .to_string(),
            schema: "dbo".to_string(),
            table: if incoming {
                "children".to_string()
            } else {
                "parents".to_string()
            },
            column: column.to_string(),
            ref_schema: "dbo".to_string(),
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
    fn groups_composite_foreign_key_columns_in_ordinal_order() {
        let mut parts = vec![
            fk_part(2, "parent_id", "id", true),
            fk_part(1, "org_id", "org_id", true),
            fk_part(1, "org_id", "id", false),
        ];
        let mut other = fk_part(1, "owner_id", "id", false);
        other.constraint_name = "fk_parent_owner".to_string();
        parts.push(other);

        let (outgoing, incoming) = group_foreign_keys(&parts);
        assert_eq!(outgoing.len(), 2);
        assert_eq!(incoming.len(), 1);
        assert_eq!(outgoing[0].name, "fk_parent_org");
        assert_eq!(outgoing[0].columns, vec!["org_id"]);
        assert_eq!(outgoing[1].name, "fk_parent_owner");
        assert_eq!(outgoing[1].columns, vec!["owner_id"]);

        let referenced_by = &incoming[0];
        assert_eq!(referenced_by.name, "fk_child_parent");
        assert_eq!(referenced_by.schema, "dbo");
        assert_eq!(referenced_by.table, "children");
        assert_eq!(referenced_by.columns, vec!["org_id", "parent_id"]);
        assert_eq!(referenced_by.ref_schema, "dbo");
        assert_eq!(referenced_by.ref_table, "parents");
        assert_eq!(referenced_by.ref_columns, vec!["org_id", "id"]);
    }

    #[test]
    fn self_referencing_foreign_key_appears_in_both_directions() {
        let mut part = fk_part(1, "manager_id", "id", false);
        part.constraint_name = "fk_employees_manager".to_string();
        part.schema = "dbo".to_string();
        part.table = "employees".to_string();
        part.ref_schema = "dbo".to_string();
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
                index_name: "ix_children".to_string(),
                unique: false,
                primary: false,
                included: false,
                key_ordinal: 1,
                index_column_id: 1,
                column_name: "parent_id".to_string(),
            },
            IndexColumnPart {
                index_name: "ix_children".to_string(),
                unique: false,
                primary: false,
                included: true,
                key_ordinal: 0,
                index_column_id: 2,
                column_name: "note".to_string(),
            },
        ];
        let indexes = group_index_parts(&parts);
        assert_eq!(indexes.len(), 1);
        assert_eq!(indexes[0].columns, vec!["parent_id"]);
        assert_eq!(indexes[0].included, vec!["note"]);
    }
}
