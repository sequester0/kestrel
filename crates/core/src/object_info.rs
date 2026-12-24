//! Detailed metadata describing a single database object.

/// Full description of a table, view or similar database object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectDetails {
    /// Schema/namespace the object belongs to.
    pub schema: String,
    /// Object name.
    pub name: String,
    /// Object kind as reported by the server (`"table"`, `"view"`, ...).
    pub kind: String,
    /// Columns in definition order.
    pub columns: Vec<ObjectColumn>,
    /// Indexes defined on the object.
    pub indexes: Vec<ObjectIndex>,
    /// Foreign keys declared on this object.
    pub foreign_keys: Vec<ForeignKey>,
    /// Foreign keys from other objects that reference this object.
    pub referenced_by: Vec<ForeignKey>,
    /// Estimated row count, when the server exposes one.
    pub row_estimate: Option<u64>,
    /// Triggers declared on the object.
    pub triggers: Vec<TriggerInfo>,
}

/// Description of a trigger declared on a database object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerInfo {
    /// Trigger name.
    pub name: String,
    /// Timing relative to the triggering statement.
    ///
    /// One of `"BEFORE"`, `"AFTER"`, or `"INSTEAD OF"`.
    pub timing: String,
    /// Events that fire the trigger (`INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`).
    pub events: Vec<String>,
    /// Whether the trigger is currently enabled.
    pub enabled: bool,
}

/// A column of a database object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectColumn {
    /// Column name.
    pub name: String,
    /// Formatted SQL type, e.g. `nvarchar(50)` or `decimal(18,2)`.
    pub sql_type: String,
    /// Whether the column accepts `NULL`.
    pub nullable: bool,
    /// Default expression, when defined.
    pub default: Option<String>,
    /// Whether the column is an identity/auto-increment column.
    pub identity: bool,
    /// Whether the column participates in the primary key.
    pub is_pk: bool,
}

/// An index defined on a database object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectIndex {
    /// Index name.
    pub name: String,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
    /// Whether the index is the primary key index.
    pub primary: bool,
    /// Key columns in index order.
    pub columns: Vec<String>,
    /// Non-key `INCLUDE` columns, when the dialect supports them.
    pub included: Vec<String>,
}

/// A foreign-key relationship.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    /// Constraint name.
    pub name: String,
    /// Schema of the referencing table.
    pub schema: String,
    /// Name of the referencing table.
    pub table: String,
    /// Columns of the referencing table.
    pub columns: Vec<String>,
    /// Schema of the referenced table.
    pub ref_schema: String,
    /// Name of the referenced table.
    pub ref_table: String,
    /// Columns of the referenced table.
    pub ref_columns: Vec<String>,
}
