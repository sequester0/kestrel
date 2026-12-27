//! Inline cell editing: finds out whether a result can be edited and applies edits.
//!
//! Edits run on their own connection, so a result is only editable when that connection sees the
//! same table and the same values as the console session that produced it.

use std::collections::HashMap;
use std::time::Duration;

use kestrel_core::sql_edit::mysql_bare_literal;
use kestrel_core::sql_guard::Dialect;
use kestrel_core::{
    CellValue, CoreError, CoreResult, EditBatch, EditColumn, EditOutcome, EditTarget, RowEdit,
    ValueClass, build_update, quote_mysql_ident, single_table_select,
};
use mysql_async::consts::StatusFlags;
use mysql_async::prelude::Queryable as _;
use mysql_async::{Column, Conn, Error, Row, Value};
use tokio::time::Instant;

use crate::config::MySqlConfig;
use crate::conn::{self, map_mysql_error};
use crate::decode::decode_row;
use crate::metadata;
use crate::provider::column;

/// Deadline for the checks on the console connection.
pub(crate) const EDIT_META_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for applying a batch, including the connection setup.
const EDIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Bounds lock waits and makes the server reject values it would otherwise cut or replace.
const EDIT_SETUP: &str = "\
SET SESSION innodb_lock_wait_timeout = 5, lock_wait_timeout = 5, \
    sql_mode = CONCAT(@@sql_mode, ',STRICT_ALL_TABLES'); \
START TRANSACTION";

/// The base table behind a result set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SourceTable {
    pub schema: String,
    pub table: String,
}

/// Table properties from the catalog.
pub(crate) struct CatalogTable {
    pub table_type: String,
    pub transactional: bool,
}

impl CatalogTable {
    /// Reads a row of [`metadata::EDIT_TABLE`].
    pub(crate) fn from_row(row: &Row) -> CoreResult<Self> {
        Ok(Self {
            table_type: column(row, 0)?,
            transactional: column(row, 1)?,
        })
    }

    fn ensure_editable(&self) -> Result<(), String> {
        if !matches!(self.table_type.as_str(), "BASE TABLE" | "SYSTEM VERSIONED") {
            return Err("only tables are editable".to_string());
        }
        if !self.transactional {
            return Err("tables without transaction support cannot be edited".to_string());
        }
        Ok(())
    }
}

/// One column from the catalog.
pub(crate) struct CatalogColumn {
    pub name: String,
    pub data_type: String,
    pub column_type: String,
    pub nullable: bool,
    pub extra: String,
    /// Position in the primary key, starting at 1.
    pub key_position: Option<u64>,
}

impl CatalogColumn {
    /// Combines the rows of [`metadata::EDIT_COLUMNS`] and [`metadata::EDIT_KEY`].
    pub(crate) fn from_rows(columns: &[Row], key: &[Row]) -> CoreResult<Vec<Self>> {
        // Table names are compared exactly: `Users` and `users` can be two tables.
        let key = key
            .iter()
            .map(|row| Ok(((column(row, 0)?, column(row, 1)?), column(row, 2)?)))
            .collect::<CoreResult<HashMap<(String, String), u64>>>()?;
        columns
            .iter()
            .map(|row| {
                let name: String = column(row, 1)?;
                let nullable: String = column(row, 4)?;
                Ok(Self {
                    key_position: key.get(&(column(row, 0)?, name.clone())).copied(),
                    name,
                    data_type: column(row, 2)?,
                    column_type: column(row, 3)?,
                    nullable: nullable == "YES",
                    extra: column(row, 5)?,
                })
            })
            .collect()
    }
}

/// Session settings that decide how the console shows values.
pub(crate) struct SessionSettings {
    pub time_zone: String,
    /// Character set the server expects statements in.
    pub client_charset: String,
    /// Character set of results; `None` when the server does not convert them.
    pub result_charset: Option<String>,
}

impl SessionSettings {
    /// Any other character set replaces or garbles text, so a key could match another row and a
    /// name another table.
    pub(crate) fn ensure_utf8mb4(&self) -> Result<(), String> {
        let is_utf8mb4 = |charset: &str| charset.eq_ignore_ascii_case("utf8mb4");
        if is_utf8mb4(&self.client_charset)
            && self.result_charset.as_deref().is_some_and(is_utf8mb4)
        {
            Ok(())
        } else {
            Err("results can only be edited while the session uses utf8mb4".to_string())
        }
    }
}

/// Primary key columns in key order.
fn key_columns(catalog: &[CatalogColumn]) -> Vec<&CatalogColumn> {
    let mut columns: Vec<_> = catalog
        .iter()
        .filter(|column| column.key_position.is_some())
        .collect();
    columns.sort_by_key(|column| column.key_position);
    columns
}

/// Finds the one table all columns of a simple `SELECT` come from.
pub(crate) fn source_table(sql: &str, columns: &[Column]) -> Result<SourceTable, String> {
    single_table_select(sql, Dialect::MySql)?;
    // The server reports `DEFAULT(id)` as the column itself, although the value differs.
    if calls_default(sql) {
        return Err("queries that use DEFAULT() cannot be edited".to_string());
    }

    let mut source: Option<SourceTable> = None;
    for column in columns.iter().filter(|column| is_base_column(column)) {
        let current = SourceTable {
            schema: column.schema_str().into_owned(),
            table: column.org_table_str().into_owned(),
        };
        match &source {
            Some(source) if *source != current => {
                return Err("query selects columns from more than one table".to_string());
            }
            _ => source = Some(current),
        }
    }
    source.ok_or_else(|| "query does not select columns from a table".to_string())
}

/// Whether `sql` may call `DEFAULT(...)`. A comment before the parenthesis counts as a call.
fn calls_default(sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    upper.match_indices("DEFAULT").any(|(index, word)| {
        upper[index + word.len()..]
            .trim_start()
            .starts_with(['(', '/', '#', '-'])
    })
}

/// Expressions come without an original table and name.
fn is_base_column(column: &Column) -> bool {
    !column.org_table_ref().is_empty() && !column.org_name_ref().is_empty()
}

/// Whether the statement that just ended left a transaction open; `None` when the server did not
/// say.
///
/// Asking the server would take a statement of its own, and stopping that one could cost the
/// connection together with the transaction.
pub(crate) fn in_transaction(client: &Conn) -> Option<bool> {
    let status = client.last_ok_packet()?.status_flags();
    Some(status.contains(StatusFlags::SERVER_STATUS_IN_TRANS))
}

/// Checks that the console session sees the same table as others. Leaves `FOUND_ROWS()` alone.
///
/// The outer error means that the connection failed, the inner one is the reason why the result
/// cannot be edited.
pub(crate) async fn check_session(
    client: &mut Conn,
    source: &SourceTable,
) -> mysql_async::Result<Result<(), String>> {
    // A temporary table hides a regular one with the same name, and only this session sees it.
    let sql = format!(
        "SHOW CREATE TABLE {}.{}",
        quote_mysql_ident(&source.schema),
        quote_mysql_ident(&source.table)
    );
    let definition = match client.query_first::<Row, _>(sql).await {
        Ok(row) => row.and_then(|row| row.get_opt::<String, _>(1)?.ok()),
        Err(Error::Server(err)) => return Ok(Err(err.message)),
        Err(err) => return Err(err),
    };
    Ok(match definition {
        Some(definition) if definition.starts_with("CREATE TEMPORARY") => {
            Err("temporary tables cannot be edited".to_string())
        }
        Some(_) => Ok(()),
        None => Err("table definition is unavailable".to_string()),
    })
}

/// Combines result and catalog metadata into an edit target.
///
/// `time_zone` is the one edits run in.
pub(crate) fn build_target(
    source: SourceTable,
    columns: &[Column],
    session: &SessionSettings,
    time_zone: &str,
    table: &CatalogTable,
    catalog: &[CatalogColumn],
) -> Result<EditTarget, String> {
    table.ensure_editable()?;
    let same_time_zone = session.time_zone == time_zone;

    let by_name: HashMap<String, &CatalogColumn> = catalog
        .iter()
        .map(|column| (column.name.to_lowercase(), column))
        .collect();
    let names: Vec<Option<String>> = columns
        .iter()
        .map(|column| is_base_column(column).then(|| column.org_name_str().to_lowercase()))
        .collect();

    let mut resolved = Vec::with_capacity(columns.len());
    for name in &names {
        let Some(name) = name else {
            resolved.push(None);
            continue;
        };
        let info = by_name
            .get(name)
            .ok_or_else(|| format!("column '{name}' was not found in the table catalog"))?;
        let class = classify(&info.data_type);
        let shifted = info.data_type.eq_ignore_ascii_case("timestamp") && !same_time_zone;
        let editable = if info.key_position.is_some() {
            Err("primary key columns cannot be edited".to_string())
        } else if is_generated(&info.extra) {
            Err("generated columns cannot be edited".to_string())
        } else if names
            .iter()
            .filter(|other| other.as_ref() == Some(name))
            .count()
            > 1
        {
            Err("column appears more than once in the result set".to_string())
        } else if class.is_none() {
            Err(format!(
                "columns of type '{}' are not editable",
                info.data_type
            ))
        } else if shifted {
            Err(
                "TIMESTAMP columns cannot be edited while the session uses its own time zone"
                    .to_string(),
            )
        } else {
            Ok(())
        };
        resolved.push(Some(EditColumn {
            name: info.name.clone(),
            sql_type: info.column_type.clone(),
            class: class.unwrap_or(ValueClass::Other),
            nullable: info.nullable,
            editable,
            // The text of a float is rounded and JSON has no equality with its text.
            comparable: !matches!(class, None | Some(ValueClass::Float | ValueClass::Json)),
        }));
    }

    let key_columns = key_columns(catalog);
    if key_columns.is_empty() {
        return Err("table has no primary key".to_string());
    }
    let mut key = Vec::with_capacity(key_columns.len());
    for column in key_columns {
        let usable = !matches!(
            classify(&column.data_type),
            None | Some(ValueClass::Float | ValueClass::Json)
        );
        // Two TIMESTAMP keys can share one local time when the clocks go back.
        if !usable || column.data_type.eq_ignore_ascii_case("timestamp") {
            return Err(format!(
                "primary key column '{}' has an unsupported type '{}'",
                column.name, column.column_type
            ));
        }
        let lower = column.name.to_lowercase();
        let position = names
            .iter()
            .position(|name| name.as_ref() == Some(&lower))
            .ok_or_else(|| {
                format!(
                    "primary key column '{}' is not included in the result set",
                    column.name
                )
            })?;
        key.push(position);
    }

    Ok(EditTarget {
        dialect: Dialect::MySql,
        database: None,
        schema: source.schema,
        table: source.table,
        columns: resolved,
        key,
    })
}

/// Classifies a catalog `data_type`; `None` for types without an exact text form.
fn classify(data_type: &str) -> Option<ValueClass> {
    Some(match data_type.to_ascii_lowercase().as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" | "bit" => {
            ValueClass::Integer
        }
        "decimal" => ValueClass::Decimal,
        "float" | "double" => ValueClass::Float,
        "date" | "time" | "datetime" | "timestamp" => ValueClass::Temporal,
        "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext" | "enum" | "set" => {
            ValueClass::Text
        }
        "json" => ValueClass::Json,
        "uuid" => ValueClass::Uuid,
        "inet4" | "inet6" => ValueClass::Other,
        _ => return None,
    })
}

/// `DEFAULT_GENERATED` only marks an expression default. Old MariaDB versions print
/// `PERSISTENT` for stored columns.
fn is_generated(extra: &str) -> bool {
    let extra = extra.to_ascii_uppercase();
    ["VIRTUAL", "STORED GENERATED", "PERSISTENT"]
        .iter()
        .any(|marker| extra.contains(marker))
}

/// Applies a validated batch in one transaction and reads the new values back.
///
/// Every early return drops the connection, which rolls the transaction back.
///
/// `time_zone` is the one TIMESTAMP values were read in.
pub(crate) async fn apply(
    config: &MySqlConfig,
    time_zone: &str,
    batch: &EditBatch,
) -> CoreResult<EditOutcome> {
    let deadline = Instant::now() + EDIT_TIMEOUT;
    let mut client = conn::connect(&config.clone().with_found_rows(), false).await?;

    let rows = tokio::time::timeout_at(deadline, apply_rows(&mut client, time_zone, batch))
        .await
        .map_err(|_| CoreError::Timeout)?;
    let rows = match rows {
        Ok(rows) => rows,
        Err(err) => {
            conn::close(client).await;
            return Err(err);
        }
    };

    match tokio::time::timeout_at(deadline, client.query_drop("COMMIT")).await {
        Err(_) => Err(CoreError::CommitUnknown(
            "timed out while committing the edit transaction; outcome is unknown".to_string(),
        )),
        Ok(Err(err @ Error::Server(_))) => Err(map_mysql_error(err)),
        Ok(Err(err)) => Err(CoreError::CommitUnknown(format!(
            "connection lost during COMMIT: {}",
            map_mysql_error(err)
        ))),
        Ok(Ok(())) => {
            conn::close(client).await;
            Ok(EditOutcome { rows })
        }
    }
}

async fn apply_rows(
    client: &mut Conn,
    time_zone: &str,
    batch: &EditBatch,
) -> CoreResult<Vec<Vec<CellValue>>> {
    client
        .exec_drop("SET SESSION time_zone = ?", (time_zone,))
        .await
        .map_err(map_mysql_error)?;
    client
        .query_drop(EDIT_SETUP)
        .await
        .map_err(map_mysql_error)?;
    lock_table(client, &batch.target).await?;

    let mut outcome = Vec::with_capacity(batch.rows.len());
    for (index, row) in batch.rows.iter().enumerate() {
        let (sql, params) = build_update(&batch.target, row)?.parameterized();
        let params: Vec<Value> = params
            .into_iter()
            .map(|value| match value {
                CellValue::Null => Value::NULL,
                other => Value::from(other.to_string()),
            })
            .collect();
        client
            .exec_drop(sql, params)
            .await
            .map_err(map_mysql_error)?;
        let matched = client.affected_rows();
        if matched != 1 {
            return Err(CoreError::EditConflict {
                row: index,
                matched,
            });
        }

        // The text protocol returns the values the way the result grid shows them.
        let mut rows: Vec<Row> = client
            .query(readback_sql(&batch.target, row)?)
            .await
            .map_err(map_mysql_error)?;
        match (rows.pop(), rows.len()) {
            (Some(row), 0) => outcome.push(decode_row(row)),
            (last, others) => {
                return Err(CoreError::EditConflict {
                    row: index,
                    matched: others as u64 + u64::from(last.is_some()),
                });
            }
        }
    }
    Ok(outcome)
}

/// Keeps the table definition from changing until the transaction ends and checks it again.
///
/// Without a transactional engine a failed batch would leave its first rows changed, and with
/// another primary key the old key values could name another row.
async fn lock_table(client: &mut Conn, target: &EditTarget) -> CoreResult<()> {
    let sql = format!(
        "SELECT 1 FROM {}.{} LIMIT 0",
        quote_mysql_ident(&target.schema),
        quote_mysql_ident(&target.table)
    );
    client.query_drop(sql).await.map_err(map_mysql_error)?;

    let (schema, table) = (target.schema.as_str(), target.table.as_str());
    let info: Option<Row> = client
        .exec_first(metadata::EDIT_TABLE, (schema, table))
        .await
        .map_err(map_mysql_error)?;
    let info = info.ok_or_else(|| CoreError::Query("the table no longer exists".to_string()))?;
    CatalogTable::from_row(&info)?
        .ensure_editable()
        .map_err(CoreError::Query)?;

    let columns: Vec<Row> = client
        .exec(metadata::EDIT_COLUMNS, (schema, table))
        .await
        .map_err(map_mysql_error)?;
    let key: Vec<Row> = client
        .exec(metadata::EDIT_KEY, (schema, table))
        .await
        .map_err(map_mysql_error)?;
    let catalog = CatalogColumn::from_rows(&columns, &key)?;
    if !still_matches(target, &catalog) {
        return Err(CoreError::Query(
            "the table has changed; run the query again".to_string(),
        ));
    }
    Ok(())
}

/// Whether the catalog still describes the key and the columns `target` was built with.
fn still_matches(target: &EditTarget, catalog: &[CatalogColumn]) -> bool {
    let key = key_columns(catalog)
        .into_iter()
        .map(|column| Some(column.name.as_str()));
    let expected = target
        .key
        .iter()
        .map(|&index| Some(target.columns.get(index)?.as_ref()?.name.as_str()));
    key.eq(expected)
        && target.columns.iter().flatten().all(|column| {
            catalog.iter().any(|current| {
                current.name == column.name && current.column_type == column.sql_type
            })
        })
}

/// Selects the edited columns of one row by its key.
fn readback_sql(target: &EditTarget, row: &RowEdit) -> CoreResult<String> {
    let column = |index: usize| {
        target
            .columns
            .get(index)
            .and_then(Option::as_ref)
            .ok_or_else(|| CoreError::Internal("validated edit column is missing".to_string()))
    };
    let columns = row
        .cells
        .iter()
        .map(|cell| Ok(quote_mysql_ident(&column(cell.col)?.name)))
        .collect::<CoreResult<Vec<_>>>()?;
    let predicates = target
        .key
        .iter()
        .zip(&row.key)
        .map(|(&index, value)| {
            let column = column(index)?;
            let text = value.to_string();
            let literal = match mysql_bare_literal(column.class, &text) {
                Some(literal) => literal.to_string(),
                // Hexadecimal digits need no escaping rule, whatever the SQL mode is.
                None => {
                    let hex: String = text.bytes().map(|byte| format!("{byte:02x}")).collect();
                    format!("_utf8mb4 X'{hex}'")
                }
            };
            Ok(format!("{} = {literal}", quote_mysql_ident(&column.name)))
        })
        .collect::<CoreResult<Vec<_>>>()?;
    Ok(format!(
        "SELECT {} FROM {}.{} WHERE {}",
        columns.join(", "),
        quote_mysql_ident(&target.schema),
        quote_mysql_ident(&target.table),
        predicates.join(" AND ")
    ))
}

#[cfg(test)]
mod tests {
    use mysql_async::consts::ColumnType;

    use super::*;

    fn result_column(table: &str, name: &str) -> Column {
        Column::new(ColumnType::MYSQL_TYPE_LONG)
            .with_schema(b"shop")
            .with_org_table(table.as_bytes())
            .with_org_name(name.as_bytes())
    }

    fn catalog_column(name: &str, column_type: &str, key: Option<u64>) -> CatalogColumn {
        let data_type = column_type.split(['(', ' ']).next().unwrap_or_default();
        CatalogColumn {
            name: name.to_string(),
            data_type: data_type.to_string(),
            column_type: column_type.to_string(),
            nullable: key.is_none(),
            extra: String::new(),
            key_position: key,
        }
    }

    fn table() -> CatalogTable {
        CatalogTable {
            table_type: "BASE TABLE".to_string(),
            transactional: true,
        }
    }

    fn target(
        table: &CatalogTable,
        time_zone: &str,
        names: &[&str],
        catalog: &[CatalogColumn],
    ) -> Result<EditTarget, String> {
        let columns: Vec<Column> = names
            .iter()
            .map(|name| result_column(if name.is_empty() { "" } else { "users" }, name))
            .collect();
        let source = source_table("SELECT * FROM users", &columns)?;
        let session = SessionSettings {
            time_zone: time_zone.to_string(),
            client_charset: "utf8mb4".to_string(),
            result_charset: Some("utf8mb4".to_string()),
        };
        build_target(source, &columns, &session, "SYSTEM", table, catalog)
    }

    fn reason(target: &EditTarget, index: usize) -> &str {
        let column = target.columns[index].as_ref().expect("base column");
        column.editable.as_ref().expect_err("read-only column")
    }

    #[test]
    fn source_table_needs_one_table_and_plain_values() {
        let users = [result_column("users", "id"), result_column("", "")];
        let source = source_table("SELECT id, 1 FROM users", &users).expect("one table");
        assert_eq!(
            (source.schema.as_str(), source.table.as_str()),
            ("shop", "users")
        );

        let mixed = [result_column("users", "id"), result_column("orders", "id")];
        assert!(source_table("SELECT * FROM users", &mixed).is_err());
        assert!(source_table("SELECT 1 FROM users", &users[1..]).is_err());
        assert!(source_table("SELECT * FROM users JOIN orders", &users).is_err());
        for sql in [
            "SELECT DEFAULT(id) AS id FROM users",
            "SELECT default /* x */ (id) AS id FROM users",
        ] {
            assert!(source_table(sql, &users).is_err(), "{sql}");
        }
        let sql = "SELECT id FROM users WHERE is_default = 1 AND kind = 'default'";
        assert!(source_table(sql, &users).is_ok());
    }

    #[test]
    fn target_follows_the_key_order_and_marks_read_only_columns() {
        let mut generated = catalog_column("total", "int", None);
        generated.extra = "STORED GENERATED".to_string();
        let mut defaulted = catalog_column("score", "int", None);
        defaulted.extra = "DEFAULT_GENERATED".to_string();
        let catalog = [
            catalog_column("a", "int unsigned", Some(2)),
            catalog_column("b", "varchar(10)", Some(1)),
            generated,
            defaulted,
            catalog_column("photo", "blob", None),
            catalog_column("ratio", "double", None),
            catalog_column("doc", "json", None),
        ];
        let names = ["A", "b", "total", "score", "photo", "ratio", "", "doc"];
        let target = target(&table(), "SYSTEM", &names, &catalog).expect("editable");
        assert_eq!(target.key, [1, 0]);
        assert_eq!(
            (target.schema.as_str(), target.table.as_str()),
            ("shop", "users")
        );
        assert!(reason(&target, 0).contains("primary key"));
        assert!(reason(&target, 2).contains("generated"));
        assert!(reason(&target, 4).contains("blob"));
        assert!(target.columns[6].is_none());
        let score = target.columns[3].as_ref().expect("score");
        assert_eq!((score.editable.clone(), score.comparable), (Ok(()), true));
        for index in [5, 7] {
            let column = target.columns[index].as_ref().expect("column");
            assert_eq!(
                (column.editable.clone(), column.comparable),
                (Ok(()), false)
            );
        }
    }

    #[test]
    fn target_is_refused_when_rows_cannot_be_identified() {
        let id = || catalog_column("id", "int", Some(1));
        let name = || catalog_column("name", "text", None);
        let error = |table: &CatalogTable, names: &[&str], catalog: &[CatalogColumn]| {
            target(table, "SYSTEM", names, catalog).expect_err("not editable")
        };
        assert!(error(&table(), &["name"], &[id(), name()]).contains("not included"));
        assert!(
            error(&table(), &["id"], &[catalog_column("id", "int", None)]).contains("no primary")
        );
        assert!(error(&table(), &["id", "gone"], &[id()]).contains("not found"));
        for column_type in ["binary(16)", "double", "timestamp"] {
            let key = [catalog_column("id", column_type, Some(1))];
            assert!(error(&table(), &["id"], &key).contains("unsupported type"));
        }
        let view = CatalogTable {
            table_type: "VIEW".to_string(),
            ..table()
        };
        assert!(error(&view, &["id"], &[id()]).contains("only tables"));
        let unsafe_engine = CatalogTable {
            transactional: false,
            ..table()
        };
        assert!(error(&unsafe_engine, &["id"], &[id()]).contains("transaction"));
    }

    #[test]
    fn timestamps_need_the_time_zone_of_the_edit_connection() {
        let catalog = [
            catalog_column("id", "int", Some(1)),
            catalog_column("seen", "timestamp", None),
            catalog_column("born", "datetime", None),
        ];
        let names = ["id", "seen", "born"];
        let same = target(&table(), "SYSTEM", &names, &catalog).expect("editable");
        assert_eq!(same.columns[1].as_ref().expect("seen").editable, Ok(()));
        let other = target(&table(), "+00:00", &names, &catalog).expect("editable");
        assert!(reason(&other, 1).contains("time zone"));
        assert_eq!(other.columns[2].as_ref().expect("born").editable, Ok(()));
    }

    #[test]
    fn readback_uses_numbers_and_hexadecimal_text() {
        let catalog = [
            catalog_column("id", "bigint unsigned", Some(1)),
            catalog_column("co`de", "varchar(10)", Some(2)),
            catalog_column("name", "text", None),
        ];
        let target =
            target(&table(), "SYSTEM", &["id", "co`de", "name"], &catalog).expect("target");
        let row = RowEdit {
            key: vec![
                CellValue::text("18446744073709551615"),
                CellValue::text("a'\\"),
            ],
            cells: vec![kestrel_core::CellEdit {
                col: 2,
                old: CellValue::Null,
                new: kestrel_core::EditValue::Text("x".into()),
            }],
        };
        assert_eq!(
            readback_sql(&target, &row).expect("SQL"),
            "SELECT `name` FROM `shop`.`users` \
             WHERE `id` = 18446744073709551615 AND `co``de` = _utf8mb4 X'61275c'"
        );
    }

    #[test]
    fn a_changed_table_is_noticed() {
        let id = |column_type| catalog_column("id", column_type, Some(1));
        let code = |key| catalog_column("code", "varchar(10)", key);
        let target = target(
            &table(),
            "SYSTEM",
            &["id", "code"],
            &[id("int"), code(None)],
        )
        .expect("editable");
        assert!(still_matches(&target, &[id("int"), code(None)]));
        assert!(!still_matches(&target, &[id("bigint"), code(None)]));
        assert!(!still_matches(&target, &[id("int"), code(Some(2))]));
        assert!(!still_matches(
            &target,
            &[catalog_column("id", "int", None), code(Some(1))]
        ));
        let retyped = catalog_column("code", "int", None);
        assert!(!still_matches(&target, &[id("int"), retyped]));
        assert!(!still_matches(&target, &[]));
    }
}
