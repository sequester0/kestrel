//! Entity-relationship diagram model.

use std::fmt;

/// Maximum number of tables included in a single diagram before it is truncated.
pub const MAX_DIAGRAM_TABLES: usize = 150;

/// Qualified identifier of a table in a diagram.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TableId {
    /// Schema/namespace, or an empty string when the table has none.
    pub schema: String,
    /// Table name.
    pub name: String,
}

impl fmt::Display for TableId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.schema.is_empty() {
            f.write_str(&self.name)
        } else {
            write!(f, "{}.{}", self.schema, self.name)
        }
    }
}

/// A column shown inside a diagram table box.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramColumn {
    /// Column name.
    pub name: String,
    /// Formatted SQL type.
    pub sql_type: String,
    /// Whether the column is part of the primary key.
    pub is_pk: bool,
    /// Whether the column is part of a foreign key.
    pub is_fk: bool,
    /// Whether the column accepts `NULL`.
    pub nullable: bool,
}

/// A table node in a diagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramTable {
    /// Qualified table identifier.
    pub id: TableId,
    /// Columns in definition order.
    pub columns: Vec<DiagramColumn>,
}

/// A relationship (foreign key) between two diagram tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramRelation {
    /// Constraint name.
    pub name: String,
    /// Referencing table.
    pub from_table: TableId,
    /// Referencing columns.
    pub from_columns: Vec<String>,
    /// Referenced table.
    pub to_table: TableId,
    /// Referenced columns.
    pub to_columns: Vec<String>,
}

/// Complete diagram payload produced by a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagramSchema {
    /// Tables included in the diagram.
    pub tables: Vec<DiagramTable>,
    /// Relationships between the included tables.
    pub relations: Vec<DiagramRelation>,
    /// Whether some tables were omitted because the scope exceeded [`MAX_DIAGRAM_TABLES`].
    pub truncated: bool,
}

/// Which portion of the database a diagram should cover.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DiagramScope {
    /// All tables in the active database.
    Database,
    /// Tables in a single schema.
    Schema(String),
    /// A single table plus the tables it relates to.
    Table(TableId),
    /// An explicit selection of tables to diagram together.
    Tables(Vec<TableId>),
}

impl DiagramScope {
    /// Builds a selected-tables scope with a sorted, duplicate-free table list.
    pub fn tables(mut ids: Vec<TableId>) -> Self {
        ids.sort();
        ids.dedup();
        Self::Tables(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(schema: &str, name: &str) -> TableId {
        TableId {
            schema: schema.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn tables_scope_sorts_and_deduplicates_ids() {
        let scope = DiagramScope::tables(vec![
            table("public", "users"),
            table("sales", "orders"),
            table("public", "users"),
            table("public", "accounts"),
        ]);
        assert_eq!(
            scope,
            DiagramScope::Tables(vec![
                table("public", "accounts"),
                table("public", "users"),
                table("sales", "orders"),
            ])
        );
    }

    #[test]
    fn tables_scope_is_order_independent() {
        let a = DiagramScope::tables(vec![table("public", "a"), table("public", "b")]);
        let b = DiagramScope::tables(vec![table("public", "b"), table("public", "a")]);
        assert_eq!(a, b);
    }
}
