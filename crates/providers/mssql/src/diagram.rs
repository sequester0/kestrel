//! Row mapping and assembly helpers for MSSQL ER diagrams.

use std::collections::{HashMap, HashSet};

use kestrel_core::{
    CoreError, CoreResult, DiagramColumn, DiagramRelation, DiagramSchema, DiagramTable,
    MAX_DIAGRAM_TABLES, TableId,
};
use tiberius::Row;

use crate::conn::map_tiberius_error;
use crate::object_info::format_mssql_type;

/// One table selected for a diagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRow {
    pub object_id: i32,
    pub id: TableId,
}

/// One column row for a selected diagram table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRow {
    pub object_id: i32,
    pub ordinal: i32,
    pub column: DiagramColumn,
}

/// One foreign-key column pair row for a diagram relation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationPart {
    pub name: String,
    pub from_table: TableId,
    pub from_column: String,
    pub to_table: TableId,
    pub to_column: String,
    pub ordinal: i32,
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

/// Maps one row of a diagram table query.
pub fn map_table_row(row: &Row) -> CoreResult<TableRow> {
    let object_id = get_opt_i32(row, "object_id")?
        .ok_or_else(|| CoreError::Query("catalog query returned NULL for object_id".to_string()))?;
    let schema = require_string(row, "schema_name")?;
    let name = require_string(row, "table_name")?;
    Ok(TableRow {
        object_id,
        id: TableId { schema, name },
    })
}

/// Maps one row of the diagram column query.
pub fn map_column_row(row: &Row) -> CoreResult<ColumnRow> {
    let object_id = get_opt_i32(row, "object_id")?
        .ok_or_else(|| CoreError::Query("catalog query returned NULL for object_id".to_string()))?;
    let ordinal = get_opt_i32(row, "ordinal")?.unwrap_or(0);
    let name = require_string(row, "column_name")?;
    let type_name = require_string(row, "type_name")?;
    let max_length = get_opt_i32(row, "max_length")?.unwrap_or(0);
    let precision = get_opt_i32(row, "precision")?.unwrap_or(0);
    let scale = get_opt_i32(row, "scale")?.unwrap_or(0);
    let nullable = get_opt_bool(row, "is_nullable")?.unwrap_or(true);
    let is_pk = get_opt_bool(row, "is_pk")?.unwrap_or(false);
    let is_fk = get_opt_bool(row, "is_fk")?.unwrap_or(false);
    Ok(ColumnRow {
        object_id,
        ordinal,
        column: DiagramColumn {
            name,
            sql_type: format_mssql_type(&type_name, max_length, precision, scale),
            is_pk,
            is_fk,
            nullable,
        },
    })
}

/// Maps one row of the diagram foreign-key query.
pub fn map_relation_part(row: &Row) -> CoreResult<RelationPart> {
    let name = require_string(row, "constraint_name")?;
    let from_table = TableId {
        schema: require_string(row, "schema_name")?,
        name: require_string(row, "table_name")?,
    };
    let from_column = require_string(row, "column_name")?;
    let to_table = TableId {
        schema: require_string(row, "ref_schema")?,
        name: require_string(row, "ref_table")?,
    };
    let to_column = require_string(row, "ref_column")?;
    let ordinal = get_opt_i32(row, "ordinal")?.unwrap_or(0);
    Ok(RelationPart {
        name,
        from_table,
        from_column,
        to_table,
        to_column,
        ordinal,
    })
}

/// Truncates a table list to [`MAX_DIAGRAM_TABLES`], returning whether rows were dropped.
pub fn apply_table_limit<T>(rows: &mut Vec<T>) -> bool {
    if rows.len() > MAX_DIAGRAM_TABLES {
        rows.truncate(MAX_DIAGRAM_TABLES);
        true
    } else {
        false
    }
}

/// Builds a diagram schema from mapped table, column and relation rows.
///
/// Relations are dropped unless both endpoints are in the loaded table set.
pub fn assemble_diagram(
    table_rows: Vec<TableRow>,
    column_rows: Vec<ColumnRow>,
    relation_parts: Vec<RelationPart>,
) -> DiagramSchema {
    let loaded: HashSet<TableId> = table_rows.iter().map(|row| row.id.clone()).collect();
    let id_to_table: HashMap<i32, TableId> = table_rows
        .iter()
        .map(|row| (row.object_id, row.id.clone()))
        .collect();

    let mut columns_by_object: HashMap<i32, Vec<(i32, DiagramColumn)>> = HashMap::new();
    for row in column_rows {
        if id_to_table.contains_key(&row.object_id) {
            columns_by_object
                .entry(row.object_id)
                .or_default()
                .push((row.ordinal, row.column));
        }
    }

    let tables = table_rows
        .iter()
        .map(|row| {
            let mut columns = columns_by_object.remove(&row.object_id).unwrap_or_default();
            columns.sort_by_key(|(ordinal, _)| *ordinal);
            DiagramTable {
                id: row.id.clone(),
                columns: columns.into_iter().map(|(_, column)| column).collect(),
            }
        })
        .collect();

    struct RelationAccum {
        name: String,
        from_table: TableId,
        to_table: TableId,
        parts: Vec<(i32, String, String)>,
    }
    type RelationKey = (String, TableId, TableId);

    let mut order: Vec<RelationKey> = Vec::new();
    let mut accum: HashMap<RelationKey, RelationAccum> = HashMap::new();
    for part in relation_parts {
        if !loaded.contains(&part.from_table) || !loaded.contains(&part.to_table) {
            continue;
        }
        let key = (
            part.name.clone(),
            part.from_table.clone(),
            part.to_table.clone(),
        );
        let entry = accum.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            RelationAccum {
                name: part.name.clone(),
                from_table: part.from_table.clone(),
                to_table: part.to_table.clone(),
                parts: Vec::new(),
            }
        });
        entry
            .parts
            .push((part.ordinal, part.from_column, part.to_column));
    }

    let mut relations = Vec::new();
    for key in order {
        let Some(mut entry) = accum.remove(&key) else {
            continue;
        };
        entry.parts.sort_by_key(|(ordinal, _, _)| *ordinal);
        relations.push(DiagramRelation {
            name: entry.name,
            from_table: entry.from_table,
            to_table: entry.to_table,
            from_columns: entry
                .parts
                .iter()
                .map(|(_, column, _)| column.clone())
                .collect(),
            to_columns: entry
                .parts
                .into_iter()
                .map(|(_, _, ref_column)| ref_column)
                .collect(),
        });
    }

    DiagramSchema {
        tables,
        relations,
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(schema: &str, name: &str) -> TableId {
        TableId {
            schema: schema.to_string(),
            name: name.to_string(),
        }
    }

    fn table_row(object_id: i32, schema: &str, name: &str) -> TableRow {
        TableRow {
            object_id,
            id: id(schema, name),
        }
    }

    #[test]
    fn truncates_tables_to_limit_and_sets_flag() {
        let mut rows: Vec<i32> = (0..=150).collect();
        assert!(apply_table_limit(&mut rows));
        assert_eq!(rows.len(), MAX_DIAGRAM_TABLES);
        assert_eq!(rows.len(), 150);

        let mut exact: Vec<i32> = (0..150).collect();
        assert!(!apply_table_limit(&mut exact));
        assert_eq!(exact.len(), 150);
    }

    #[test]
    fn drops_relations_with_missing_endpoints_and_orders_composite_columns() {
        let parents = id("dbo", "parents");
        let children = id("dbo", "children");
        let missing = id("dbo", "missing");

        let table_rows = vec![
            table_row(1, "dbo", "parents"),
            table_row(2, "dbo", "children"),
        ];
        let column_rows = vec![ColumnRow {
            object_id: 2,
            ordinal: 2,
            column: DiagramColumn {
                name: "parent_id".to_string(),
                sql_type: "int".to_string(),
                is_pk: true,
                is_fk: true,
                nullable: false,
            },
        }];
        let relation_parts = vec![
            RelationPart {
                name: "fk_children_parent".to_string(),
                from_table: children.clone(),
                from_column: "parent_id".to_string(),
                to_table: parents.clone(),
                to_column: "id".to_string(),
                ordinal: 2,
            },
            RelationPart {
                name: "fk_children_parent".to_string(),
                from_table: children.clone(),
                from_column: "org_id".to_string(),
                to_table: parents.clone(),
                to_column: "org_id".to_string(),
                ordinal: 1,
            },
            RelationPart {
                name: "fk_missing".to_string(),
                from_table: parents.clone(),
                from_column: "id".to_string(),
                to_table: missing,
                to_column: "id".to_string(),
                ordinal: 1,
            },
        ];

        let schema = assemble_diagram(table_rows, column_rows, relation_parts);
        assert_eq!(schema.tables.len(), 2);
        assert_eq!(schema.tables[1].columns.len(), 1);
        assert_eq!(schema.relations.len(), 1);
        let relation = &schema.relations[0];
        assert_eq!(relation.name, "fk_children_parent");
        assert_eq!(relation.from_columns, vec!["org_id", "parent_id"]);
        assert_eq!(relation.to_columns, vec!["org_id", "id"]);
        assert!(!schema.truncated);
    }
}
