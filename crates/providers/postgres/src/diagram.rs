//! Row mapping and assembly helpers for PostgreSQL ER diagrams.

use std::collections::{HashMap, HashSet};

use kestrel_core::{
    CoreError, CoreResult, DiagramColumn, DiagramRelation, DiagramSchema, DiagramTable,
    MAX_DIAGRAM_TABLES, TableId,
};
use tokio_postgres::Row;

use crate::provider::map_pg_error;

/// One table selected for a diagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRow {
    pub oid: u32,
    pub id: TableId,
}

/// One column row for a selected diagram table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnRow {
    pub table_oid: u32,
    pub ordinal: i16,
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
    pub ordinal: i64,
}

fn get_string(row: &Row, column: &str) -> CoreResult<String> {
    row.try_get::<_, Option<String>>(column)
        .map_err(map_pg_error)?
        .ok_or_else(|| CoreError::Query(format!("catalog query returned NULL for {column}")))
}

/// Maps one row of a diagram table query.
pub fn map_table_row(row: &Row) -> CoreResult<TableRow> {
    let oid: u32 = row.try_get("oid").map_err(map_pg_error)?;
    let schema = get_string(row, "schema_name")?;
    let name = get_string(row, "table_name")?;
    Ok(TableRow {
        oid,
        id: TableId { schema, name },
    })
}

/// Maps one row of `metadata::DIAGRAM_COLUMNS`.
pub fn map_column_row(row: &Row) -> CoreResult<ColumnRow> {
    let table_oid: u32 = row.try_get("table_oid").map_err(map_pg_error)?;
    let ordinal: i16 = row.try_get("ordinal").map_err(map_pg_error)?;
    let name = get_string(row, "column_name")?;
    let sql_type = get_string(row, "type_name")?;
    let nullable: bool = row.try_get("nullable").map_err(map_pg_error)?;
    let is_pk: bool = row.try_get("is_pk").map_err(map_pg_error)?;
    let is_fk: bool = row.try_get("is_fk").map_err(map_pg_error)?;
    Ok(ColumnRow {
        table_oid,
        ordinal,
        column: DiagramColumn {
            name,
            sql_type,
            is_pk,
            is_fk,
            nullable,
        },
    })
}

/// Maps one row of `metadata::DIAGRAM_FOREIGN_KEYS`.
pub fn map_relation_part(row: &Row) -> CoreResult<RelationPart> {
    let name = get_string(row, "constraint_name")?;
    let from_table = TableId {
        schema: get_string(row, "schema_name")?,
        name: get_string(row, "table_name")?,
    };
    let from_column = get_string(row, "column_name")?;
    let to_table = TableId {
        schema: get_string(row, "ref_schema")?,
        name: get_string(row, "ref_table")?,
    };
    let to_column = get_string(row, "ref_column")?;
    let ordinal: i64 = row.try_get("ordinal").map_err(map_pg_error)?;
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
    let oid_to_id: HashMap<u32, TableId> = table_rows
        .iter()
        .map(|row| (row.oid, row.id.clone()))
        .collect();

    let mut columns_by_oid: HashMap<u32, Vec<(i16, DiagramColumn)>> = HashMap::new();
    for row in column_rows {
        if oid_to_id.contains_key(&row.table_oid) {
            columns_by_oid
                .entry(row.table_oid)
                .or_default()
                .push((row.ordinal, row.column));
        }
    }

    let tables = table_rows
        .iter()
        .map(|row| {
            let mut columns = columns_by_oid.remove(&row.oid).unwrap_or_default();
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
        parts: Vec<(i64, String, String)>,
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

    fn table_row(oid: u32, schema: &str, name: &str) -> TableRow {
        TableRow {
            oid,
            id: id(schema, name),
        }
    }

    #[test]
    fn truncates_tables_to_limit_and_sets_flag() {
        let mut rows: Vec<u32> = (0..=150).collect();
        assert!(apply_table_limit(&mut rows));
        assert_eq!(rows.len(), MAX_DIAGRAM_TABLES);
        assert_eq!(rows.len(), 150);

        let mut exact: Vec<u32> = (0..150).collect();
        assert!(!apply_table_limit(&mut exact));
        assert_eq!(exact.len(), 150);
    }

    #[test]
    fn drops_relations_with_missing_endpoints_and_orders_composite_columns() {
        let parents = id("public", "parents");
        let children = id("public", "children");
        let missing = id("public", "missing");

        let table_rows = vec![
            table_row(1, "public", "parents"),
            table_row(2, "public", "children"),
        ];
        let column_rows = vec![ColumnRow {
            table_oid: 2,
            ordinal: 2,
            column: DiagramColumn {
                name: "parent_id".to_string(),
                sql_type: "integer".to_string(),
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
