//! Live PostgreSQL integration tests.
//!
//! These tests are ignored by default. Run them against a disposable database with:
//!
//! ```text
//! $env:KESTREL_TEST_POSTGRES_URL = "host=localhost user=postgres password=secret dbname=postgres"
//! cargo test -p kestrel-provider-postgres --test live -- --ignored
//! ```
//!
//! The database user must be able to create and drop a temporary sequence for the server-side
//! read-only test; when it cannot, that test is skipped with a message.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kestrel_core::{
    CancellationToken, CellEdit, CellValue, ConnectionProvider, CoreError, DiagramScope, EditBatch,
    EditTarget, EditValue, Editability, ExplainMode, ExplainRequest, QueryRequest, RowEdit,
    SqlProvider, TableId, TableRef, TabularResult,
};
use kestrel_provider_postgres::PostgresProvider;
use tokio_postgres::Config;

fn base_config() -> Option<Config> {
    let url = std::env::var("KESTREL_TEST_POSTGRES_URL").ok()?;
    Some(
        url.parse()
            .expect("KESTREL_TEST_POSTGRES_URL must be a valid postgres connection string"),
    )
}

async fn connect(read_only: bool) -> Option<PostgresProvider> {
    let config = base_config()?;
    Some(
        PostgresProvider::connect_with_config(config, read_only)
            .await
            .expect("failed to connect to KESTREL_TEST_POSTGRES_URL"),
    )
}

fn cell<'a>(result: &'a TabularResult, column: &str) -> &'a CellValue {
    let index = result
        .columns
        .iter()
        .position(|candidate| candidate.name == column)
        .unwrap_or_else(|| panic!("missing column {column} in {:?}", result.columns));
    &result.rows[0][index]
}

fn text(cell: &CellValue) -> &str {
    match cell {
        CellValue::Text(value) => value,
        other => panic!("expected text, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn connects_and_disconnects() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    provider.test_connection().await.expect("ping");
    assert!(!provider.read_only());
    provider.disconnect().await.expect("disconnect");
    assert!(matches!(
        provider.test_connection().await,
        Err(CoreError::Connection(_))
    ));
    assert!(matches!(
        provider.execute(QueryRequest::new("SELECT 1")).await,
        Err(CoreError::Connection(_))
    ));
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn lists_catalogs() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let databases = provider.list_databases().await.expect("list databases");
    assert!(!databases.is_empty());

    let tables = provider
        .list_tables(Some("public"))
        .await
        .expect("list tables");
    assert!(
        tables
            .iter()
            .all(|table| table.schema.as_deref() == Some("public"))
    );
    assert!(tables.iter().all(|table| !table.kind.is_empty()));

    let pg_class = TableRef {
        schema: Some("pg_catalog".to_string()),
        name: "pg_class".to_string(),
        kind: "table".to_string(),

        row_estimate: None,
    };
    let columns = provider
        .describe_table(&pg_class)
        .await
        .expect("describe pg_class");
    assert!(columns.iter().any(|column| column.name == "relname"));
    assert!(columns.iter().all(|column| column.type_name.is_some()));
    assert!(columns.iter().all(|column| column.nullable.is_some()));
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn decodes_wide_type_matrix() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let sql = r#"
        SELECT
            TRUE AS b,
            42::int2 AS i2,
            (-7)::int4 AS i4,
            9000000000::int8 AS i8,
            1.5::float4 AS f4,
            (-2.25)::float8 AS f8,
            12.34::numeric AS num,
            'Ayşe'::text AS txt,
            '{"a": 1}'::json AS j,
            '{"b": 2}'::jsonb AS jb,
            'deadbeef-0123-4567-89ab-cdef00112233'::uuid AS u,
            DATE '2000-01-01' AS d,
            TIME '12:34:56.789' AS t,
            TIMESTAMP '2000-01-01 00:00:01.5' AS ts,
            TIMESTAMPTZ '2000-01-01 00:00:00+00' AS tstz,
            INTERVAL '1 year 2 mons 3 days 04:05:06.789' AS iv,
            '\xdead'::bytea AS by,
            '192.168.1.1'::inet AS inet,
            '10.0.0.0/8'::cidr AS cidr,
            ARRAY[1, NULL, 3]::int4[] AS arr
    "#;
    let result = provider
        .execute(QueryRequest::new(sql))
        .await
        .expect("wide select");

    assert_eq!(cell(&result, "b"), &CellValue::Bool(true));
    assert_eq!(cell(&result, "i2"), &CellValue::Int(42));
    assert_eq!(cell(&result, "i4"), &CellValue::Int(-7));
    assert_eq!(cell(&result, "i8"), &CellValue::Int(9_000_000_000));
    assert_eq!(cell(&result, "f4"), &CellValue::Float(1.5));
    assert_eq!(cell(&result, "f8"), &CellValue::Float(-2.25));
    assert_eq!(text(cell(&result, "num")), "12.34");
    assert_eq!(text(cell(&result, "txt")), "Ayşe");
    assert!(text(cell(&result, "j")).contains("\"a\""));
    assert!(text(cell(&result, "jb")).contains("\"b\""));
    assert_eq!(
        text(cell(&result, "u")),
        "deadbeef-0123-4567-89ab-cdef00112233"
    );
    assert_eq!(text(cell(&result, "d")), "2000-01-01");
    assert_eq!(text(cell(&result, "t")), "12:34:56.789");
    assert_eq!(text(cell(&result, "ts")), "2000-01-01 00:00:01.5");
    assert_eq!(text(cell(&result, "tstz")), "2000-01-01 00:00:00+00");
    assert_eq!(
        text(cell(&result, "iv")),
        "1 year 2 mons 3 days 04:05:06.789"
    );
    assert_eq!(
        cell(&result, "by"),
        &CellValue::Bytes([0xde, 0xad].as_slice().into())
    );
    assert_eq!(text(cell(&result, "inet")), "192.168.1.1");
    assert_eq!(text(cell(&result, "cidr")), "10.0.0.0/8");
    assert_eq!(text(cell(&result, "arr")), "{1,NULL,3}");
    assert_eq!(result.row_count(), 1);
    assert!(!result.truncated);
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn applies_max_rows_and_truncated_flag() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let result = provider
        .execute(QueryRequest::new("SELECT generate_series(1, 50) AS n").with_max_rows(10))
        .await
        .expect("limited select");

    assert_eq!(result.columns.len(), 1);
    assert_eq!(result.columns[0].name, "n");
    assert_eq!(result.row_count(), 10);
    assert!(result.truncated);
    assert_eq!(result.rows[0][0], CellValue::Int(1));
    assert_eq!(result.rows[9][0], CellValue::Int(10));
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn blocks_writes_in_read_only_mode() {
    let Some(provider) = connect(true).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    // Layer 1: the string guard rejects the statement before it reaches the server.
    assert!(matches!(
        provider
            .execute(QueryRequest::new(
                "CREATE TABLE kestrel_should_not_exist (id int)"
            ))
            .await,
        Err(CoreError::ReadOnlyViolation(_))
    ));

    // Layer 2: `nextval` is a plain SELECT from the guard's point of view but performs a write,
    // so only the read-only transaction can reject it.
    let Some(writable) = connect(false).await else {
        return;
    };
    let sequence = format!(
        "kestrel_test_seq_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    if let Err(err) = writable
        .execute(QueryRequest::new(format!("CREATE SEQUENCE {sequence}")))
        .await
    {
        eprintln!("skipping layer-2 check: cannot create a sequence: {err}");
        return;
    }

    let outcome = provider
        .execute(QueryRequest::new(format!("SELECT nextval('{sequence}')")))
        .await;
    let _ = writable
        .execute(QueryRequest::new(format!(
            "DROP SEQUENCE IF EXISTS {sequence}"
        )))
        .await;

    assert!(
        matches!(outcome, Err(CoreError::ReadOnlyViolation(_))),
        "expected the server-side read-only transaction to reject nextval, got {outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn cancels_queries_and_reuses_the_connection() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let token = CancellationToken::new();
    let canceller = {
        let token = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            token.cancel();
        })
    };

    let started = Instant::now();
    let cancelled = provider
        .execute(
            QueryRequest::new("SELECT pg_sleep(30)")
                .with_cancel(token)
                .with_timeout(Duration::from_secs(20)),
        )
        .await;
    canceller.await.expect("canceller task");
    assert!(
        matches!(cancelled, Err(CoreError::Cancelled)),
        "{cancelled:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));

    // The connection must be usable again after the drain.
    let reused = provider
        .execute(QueryRequest::new("SELECT 1 AS one"))
        .await
        .expect("query after cancellation");
    assert_eq!(reused.rows[0][0], CellValue::Int(1));

    let timed_out = provider
        .execute(QueryRequest::new("SELECT pg_sleep(30)").with_timeout(Duration::from_millis(300)))
        .await;
    assert!(
        matches!(timed_out, Err(CoreError::Timeout)),
        "{timed_out:?}"
    );

    let reused = provider
        .execute(QueryRequest::new("SELECT 2 AS two"))
        .await
        .expect("query after timeout");
    assert_eq!(reused.rows[0][0], CellValue::Int(2));
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn runs_multi_statement_scripts() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let result = provider
        .execute(QueryRequest::new("SELECT 1 AS a; SELECT 2 AS b"))
        .await
        .expect("multi statement script");
    assert_eq!(result.columns.len(), 1);
    assert_eq!(result.columns[0].name, "b");
    assert_eq!(result.row_count(), 1);
    assert_eq!(text(&result.rows[0][0]), "2");

    let Some(read_only) = connect(true).await else {
        return;
    };
    let read_only_result = read_only
        .execute(QueryRequest::new("SELECT 3 AS c; SELECT 4 AS d"))
        .await
        .expect("read-only multi statement script");
    assert_eq!(read_only_result.columns[0].name, "d");
    assert_eq!(text(&read_only_result.rows[0][0]), "4");

    // The string guard still runs before the read-only transaction wrapper.
    assert!(matches!(
        read_only
            .execute(QueryRequest::new(
                "SELECT 1; CREATE TABLE kestrel_should_not_exist (id int)"
            ))
            .await,
        Err(CoreError::ReadOnlyViolation(_))
    ));
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn reports_invalid_sql_as_query_errors() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let error = provider
        .execute(QueryRequest::new(
            "SELECT * FROM kestrel_table_that_does_not_exist",
        ))
        .await
        .expect_err("missing table must fail");
    assert!(matches!(error, CoreError::Query(_)), "{error:?}");
}

fn unique_suffix() -> String {
    format!(
        "{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    )
}

fn editable_target(result: &TabularResult) -> Arc<EditTarget> {
    match &result.editability {
        Editability::Editable(target) => target.clone(),
        other => panic!("expected editable target, got {other:?}"),
    }
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn inline_edit_happy_path_and_alias_swap() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let table = format!("kestrel_edit_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, name text NOT NULL, score int NULL, note text NULL)"
        )))
        .await
        .expect("create table");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'alpha', 10, NULL), (2, 'beta', 20, 'keep')"
        )))
        .await
        .expect("insert rows");

    let result = provider
        .execute(
            QueryRequest::new(format!(
                "SELECT id, name, score, note FROM {table} ORDER BY id"
            ))
            .with_resolve_edit_target(true),
        )
        .await
        .expect("select with edit target");
    let target = editable_target(&result);
    assert_eq!(target.key, vec![0]);
    assert_eq!(target.columns.len(), 4);
    let id_column = target.columns[0].as_ref().expect("id column");
    assert_eq!(id_column.name, "id");
    assert!(id_column.editable.is_err());
    assert_eq!(
        target.columns[1].as_ref().expect("name column").name,
        "name"
    );

    let batch = EditBatch {
        target: target.clone(),
        rows: vec![RowEdit {
            key: vec![result.rows[0][0].clone()],
            cells: vec![
                CellEdit {
                    col: 1,
                    old: result.rows[0][1].clone(),
                    new: EditValue::Text(Arc::from("Ayşe O'Neil")),
                },
                CellEdit {
                    col: 2,
                    old: result.rows[0][2].clone(),
                    new: EditValue::Null,
                },
                CellEdit {
                    col: 3,
                    old: result.rows[0][3].clone(),
                    new: EditValue::Text(Arc::from("back\\slash")),
                },
            ],
        }],
        read_only: false,
    };
    let outcome = provider.apply_edits(batch).await.expect("apply edits");
    assert_eq!(outcome.rows.len(), 1);
    assert_eq!(outcome.rows[0][0], CellValue::text("Ayşe O'Neil"));
    assert_eq!(outcome.rows[0][1], CellValue::Null);
    assert_eq!(outcome.rows[0][2], CellValue::text("back\\slash"));

    let aliased = provider
        .execute(
            QueryRequest::new(format!(
                "SELECT t.name AS display_name, t.id AS ident, t.score AS points \
                 FROM {table} AS t WHERE t.id = 2"
            ))
            .with_resolve_edit_target(true),
        )
        .await
        .expect("aliased select");
    let aliased_target = editable_target(&aliased);
    assert_eq!(aliased_target.key, vec![1]);
    assert_eq!(
        aliased_target.columns[0].as_ref().expect("name").name,
        "name"
    );
    assert!(
        aliased_target.columns[1]
            .as_ref()
            .expect("id")
            .editable
            .is_err()
    );

    let outcome = provider
        .apply_edits(EditBatch {
            target: aliased_target,
            rows: vec![RowEdit {
                key: vec![aliased.rows[0][1].clone()],
                cells: vec![CellEdit {
                    col: 0,
                    old: aliased.rows[0][0].clone(),
                    new: EditValue::Text(Arc::from("Değişti")),
                }],
            }],
            read_only: false,
        })
        .await
        .expect("apply aliased edit");
    assert_eq!(outcome.rows[0][0], CellValue::text("Değişti"));

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn inline_edit_rejects_views_and_trigger_failures_roll_back() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let suffix = unique_suffix();
    let table = format!("kestrel_edit_{suffix}");
    let view = format!("kestrel_edit_view_{suffix}");
    let function = format!("kestrel_edit_fn_{suffix}");
    let trigger = format!("kestrel_edit_trg_{suffix}");
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, name text NOT NULL)"
        )))
        .await
        .expect("create table");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'alpha')"
        )))
        .await
        .expect("insert row");
    provider
        .execute(QueryRequest::new(format!(
            "CREATE VIEW {view} AS SELECT id, name FROM {table}"
        )))
        .await
        .expect("create view");

    let view_result = provider
        .execute(
            QueryRequest::new(format!("SELECT id, name FROM {view}"))
                .with_resolve_edit_target(true),
        )
        .await
        .expect("select view");
    assert!(
        matches!(view_result.editability, Editability::Unavailable(_)),
        "views must not be editable: {:?}",
        view_result.editability
    );

    let trigger_created = provider
        .execute(QueryRequest::new(format!(
            "CREATE OR REPLACE FUNCTION {function}() RETURNS trigger AS $$ \
             BEGIN IF NEW.name = 'blocked' THEN RAISE EXCEPTION 'blocked by trigger'; END IF; \
             RETURN NEW; END; $$ LANGUAGE plpgsql"
        )))
        .await
        .is_ok()
        && provider
            .execute(QueryRequest::new(format!(
                "CREATE TRIGGER {trigger} BEFORE UPDATE ON {table} FOR EACH ROW EXECUTE FUNCTION {function}()"
            )))
            .await
            .is_ok();

    if trigger_created {
        let result = provider
            .execute(
                QueryRequest::new(format!("SELECT id, name FROM {table}"))
                    .with_resolve_edit_target(true),
            )
            .await
            .expect("select for trigger");
        let target = editable_target(&result);
        let error = provider
            .apply_edits(EditBatch {
                target,
                rows: vec![RowEdit {
                    key: vec![CellValue::Int(1)],
                    cells: vec![CellEdit {
                        col: 1,
                        old: result.rows[0][1].clone(),
                        new: EditValue::Text(Arc::from("blocked")),
                    }],
                }],
                read_only: false,
            })
            .await
            .expect_err("trigger must reject the edit");
        assert!(matches!(error, CoreError::Query(_)), "{error:?}");
        let check = provider
            .execute(QueryRequest::new(format!(
                "SELECT name FROM {table} WHERE id = 1"
            )))
            .await
            .expect("check row");
        assert_eq!(check.rows[0][0], CellValue::text("alpha"));
    }

    let _ = provider
        .execute(QueryRequest::new(format!("DROP VIEW IF EXISTS {view}")))
        .await;
    let _ = provider
        .execute(QueryRequest::new(format!(
            "DROP FUNCTION IF EXISTS {function}() CASCADE"
        )))
        .await;
    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn inline_edit_conflict_rolls_back_batch() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let table = format!("kestrel_edit_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, name text NOT NULL)"
        )))
        .await
        .expect("create table");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'alpha'), (2, 'beta')"
        )))
        .await
        .expect("insert rows");
    let result = provider
        .execute(
            QueryRequest::new(format!("SELECT id, name FROM {table} ORDER BY id"))
                .with_resolve_edit_target(true),
        )
        .await
        .expect("select");
    let target = editable_target(&result);

    let error = provider
        .apply_edits(EditBatch {
            target,
            rows: vec![
                RowEdit {
                    key: vec![CellValue::Int(1)],
                    cells: vec![CellEdit {
                        col: 1,
                        old: CellValue::text("alpha"),
                        new: EditValue::Text(Arc::from("changed")),
                    }],
                },
                RowEdit {
                    key: vec![CellValue::Int(2)],
                    cells: vec![CellEdit {
                        col: 1,
                        old: CellValue::text("stale"),
                        new: EditValue::Text(Arc::from("changed2")),
                    }],
                },
            ],
            read_only: false,
        })
        .await
        .expect_err("stale second row must conflict");
    assert!(
        matches!(error, CoreError::EditConflict { row: 1, matched: 0 }),
        "{error:?}"
    );

    let check = provider
        .execute(QueryRequest::new(format!(
            "SELECT id, name FROM {table} ORDER BY id"
        )))
        .await
        .expect("check rows");
    assert_eq!(check.rows[0][1], CellValue::text("alpha"));
    assert_eq!(check.rows[1][1], CellValue::text("beta"));

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn explain_dml_rolls_back_and_keeps_connection_clean() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let table = format!("kestrel_explain_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, name text NOT NULL)"
        )))
        .await
        .expect("create table");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'alpha')"
        )))
        .await
        .expect("insert row");

    for mode in [ExplainMode::Estimated, ExplainMode::Actual] {
        let plan = provider
            .explain(ExplainRequest::new(
                format!("INSERT INTO {table} VALUES (2, 'ghost')"),
                mode,
            ))
            .await
            .expect("explain insert");
        assert_eq!(plan.mode, mode);
        assert!(plan.parse_error.is_none(), "{:?}", plan.parse_error);
        assert!(!plan.nodes.is_empty());
    }

    let plan = provider
        .explain(ExplainRequest::new(
            format!("UPDATE {table} SET name = 'changed' WHERE id = 1"),
            ExplainMode::Actual,
        ))
        .await
        .expect("explain update");
    assert_eq!(plan.mode, ExplainMode::Actual);

    let check = provider
        .execute(QueryRequest::new(format!(
            "SELECT id, name FROM {table} ORDER BY id"
        )))
        .await
        .expect("check table contents");
    assert_eq!(check.row_count(), 1);
    assert_eq!(check.rows[0][0], CellValue::Int(1));
    assert_eq!(check.rows[0][1], CellValue::text("alpha"));

    let after = provider
        .execute(QueryRequest::new("SELECT 42 AS answer"))
        .await
        .expect("execute after explain");
    assert_eq!(after.columns.len(), 1);
    assert_eq!(after.columns[0].name, "answer");
    assert_eq!(after.rows[0][0], CellValue::Int(42));

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn explain_rejects_multi_statement_script_and_keeps_table() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    let table = format!("kestrel_explain_multi_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY)"
        )))
        .await
        .expect("create table");

    for mode in [ExplainMode::Estimated, ExplainMode::Actual] {
        let err = provider
            .explain(ExplainRequest::new(
                format!("SELECT 1; DROP TABLE {table}"),
                mode,
            ))
            .await
            .expect_err("multi-statement EXPLAIN must be rejected");
        assert!(matches!(err, CoreError::Query(_)), "{err:?}");
    }

    provider
        .execute(QueryRequest::new(format!("SELECT 1 FROM {table}")))
        .await
        .expect("table must still exist");

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn explain_uses_dedicated_connection_and_preserves_open_transaction() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin transaction");
    provider
        .execute(QueryRequest::new(
            "SET LOCAL application_name = 'kestrel_explain_tx'",
        ))
        .await
        .expect("set transaction-local setting");

    let plan = provider
        .explain(ExplainRequest::new("SELECT 1", ExplainMode::Actual))
        .await
        .expect("explain while user transaction is open");
    assert!(!plan.nodes.is_empty());

    let check = provider
        .execute(QueryRequest::new(
            "SELECT current_setting('application_name') AS app",
        ))
        .await
        .expect("query on the console connection");
    assert_eq!(text(&check.rows[0][0]), "kestrel_explain_tx");

    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback transaction");
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn user_transaction_rollback_and_commit_survive_selects() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let table = format!("kestrel_tx_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, name text NOT NULL)"
        )))
        .await
        .expect("create table");

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'rolled-back')"
        )))
        .await
        .expect("insert inside rollback transaction");
    let visible = provider
        .execute(QueryRequest::new(format!(
            "SELECT name FROM {table} WHERE id = 1"
        )))
        .await
        .expect("select inside rollback transaction");
    assert_eq!(visible.rows[0][0], CellValue::text("rolled-back"));
    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback");

    let after_rollback = provider
        .execute(QueryRequest::new(format!(
            "SELECT id FROM {table} ORDER BY id"
        )))
        .await
        .expect("select after rollback");
    assert!(after_rollback.rows.is_empty(), "{:?}", after_rollback.rows);

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin commit transaction");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (2, 'committed')"
        )))
        .await
        .expect("insert inside commit transaction");
    let visible = provider
        .execute(QueryRequest::new(format!(
            "SELECT name FROM {table} WHERE id = 2"
        )))
        .await
        .expect("select inside commit transaction");
    assert_eq!(visible.rows[0][0], CellValue::text("committed"));
    provider
        .execute(QueryRequest::new("COMMIT"))
        .await
        .expect("commit");

    let after_commit = provider
        .execute(QueryRequest::new(format!(
            "SELECT name FROM {table} WHERE id = 2"
        )))
        .await
        .expect("select after commit");
    assert_eq!(after_commit.rows[0][0], CellValue::text("committed"));

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn begin_read_only_stays_read_only_across_selects() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let table = format!("kestrel_read_only_tx_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY)"
        )))
        .await
        .expect("create table");

    provider
        .execute(QueryRequest::new("BEGIN READ ONLY"))
        .await
        .expect("begin read-only transaction");
    let before = provider
        .execute(QueryRequest::new("SHOW transaction_read_only"))
        .await
        .expect("show before select");
    assert_eq!(text(&before.rows[0][0]), "on");

    let selected = provider
        .execute(QueryRequest::new("SELECT generate_series(1, 5) AS n"))
        .await
        .expect("select inside read-only transaction");
    assert_eq!(selected.row_count(), 5);

    let after = provider
        .execute(QueryRequest::new("SHOW transaction_read_only"))
        .await
        .expect("show after select");
    assert_eq!(text(&after.rows[0][0]), "on");

    let error = provider
        .execute(QueryRequest::new(format!("INSERT INTO {table} VALUES (1)")))
        .await
        .expect_err("writes must still be rejected after selects");
    assert!(
        matches!(error, CoreError::ReadOnlyViolation(_)),
        "{error:?}"
    );

    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback");
    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn user_transaction_select_cursor_truncates_and_keeps_transaction_open() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin");
    provider
        .execute(QueryRequest::new(
            "SET LOCAL application_name = 'kestrel_cursor_tx'",
        ))
        .await
        .expect("set transaction-local setting");

    let result = provider
        .execute(QueryRequest::new("SELECT generate_series(1, 100000) AS n").with_max_rows(10))
        .await
        .expect("limited select inside transaction");
    assert_eq!(result.columns.len(), 1);
    assert_eq!(result.columns[0].name, "n");
    assert_eq!(result.row_count(), 10);
    assert!(result.truncated);
    assert_eq!(result.rows[0][0], CellValue::Int(1));
    assert_eq!(result.rows[9][0], CellValue::Int(10));

    let check = provider
        .execute(QueryRequest::new(
            "SELECT current_setting('application_name') AS app",
        ))
        .await
        .expect("transaction must remain open after truncated select");
    assert_eq!(text(&check.rows[0][0]), "kestrel_cursor_tx");

    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback");
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn user_transaction_supports_params_trailing_semicolon_show_and_explain() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin");
    provider
        .execute(QueryRequest::new(
            "SET LOCAL application_name = 'kestrel_tx_probe'",
        ))
        .await
        .expect("set transaction-local setting");

    let parameterized = provider
        .execute(QueryRequest::new("SELECT $1::int + 1 AS n").with_params(vec![CellValue::Int(41)]))
        .await
        .expect("parameterized select inside transaction");
    assert_eq!(parameterized.rows[0][0], CellValue::Int(42));

    let trailing = provider
        .execute(QueryRequest::new("SELECT 7 AS n; -- trailing comment"))
        .await
        .expect("trailing semicolon and comment inside transaction");
    assert_eq!(trailing.rows[0][0], CellValue::Int(7));

    let commented = provider
        .execute(QueryRequest::new("SELECT 8 AS n; /* tail */"))
        .await
        .expect("trailing block comment inside transaction");
    assert_eq!(commented.rows[0][0], CellValue::Int(8));

    let show = provider
        .execute(QueryRequest::new("SHOW server_version"))
        .await
        .expect("show inside transaction");
    assert!(!show.columns.is_empty());
    assert!(!show.rows.is_empty());

    let explain = provider
        .execute(QueryRequest::new("EXPLAIN SELECT 1"))
        .await
        .expect("explain inside transaction");
    assert!(!explain.columns.is_empty());
    assert!(!explain.rows.is_empty());

    let check = provider
        .execute(QueryRequest::new(
            "SELECT current_setting('application_name') AS app",
        ))
        .await
        .expect("transaction must remain open after show and explain");
    assert_eq!(check.row_count(), 1);
    assert_eq!(text(&check.rows[0][0]), "kestrel_tx_probe");

    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback");
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn failed_select_aborts_user_transaction_until_rollback() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin");
    let error = provider
        .execute(QueryRequest::new(
            "SELECT 1 / (n - 1) AS boom FROM generate_series(1, 2) AS n",
        ))
        .await
        .expect_err("division by zero must fail");
    assert!(matches!(error, CoreError::Query(_)), "{error:?}");

    let aborted = provider
        .execute(QueryRequest::new("SELECT 1 AS one"))
        .await
        .expect_err("aborted transaction must reject selects");
    assert!(matches!(aborted, CoreError::Query(_)), "{aborted:?}");

    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback");
    let recovered = provider
        .execute(QueryRequest::new("SELECT 1 AS one"))
        .await
        .expect("select after rollback");
    assert_eq!(recovered.rows[0][0], CellValue::Int(1));
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn autocommit_select_still_resolves_editability() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let table = format!("kestrel_edit_auto_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, name text NOT NULL)"
        )))
        .await
        .expect("create table");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'alpha')"
        )))
        .await
        .expect("insert row");

    let result = provider
        .execute(
            QueryRequest::new(format!("SELECT id, name FROM {table} WHERE id = 1"))
                .with_resolve_edit_target(true),
        )
        .await
        .expect("autocommit select");
    assert!(
        matches!(result.editability, Editability::Editable(_)),
        "autocommit select must remain editable: {:?}",
        result.editability
    );

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin");
    let in_transaction = provider
        .execute(
            QueryRequest::new(format!("SELECT id, name FROM {table} WHERE id = 1"))
                .with_resolve_edit_target(true),
        )
        .await
        .expect("select inside transaction");
    match &in_transaction.editability {
        Editability::Unavailable(message) => assert!(
            message.contains("Commit or roll back"),
            "unexpected message: {message}"
        ),
        other => panic!("expected unavailable editability inside transaction, got {other:?}"),
    }
    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback");

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn non_portal_select_inside_transaction_skips_editability_resolution() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let table = format!("kestrel_edit_call_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, call text NOT NULL)"
        )))
        .await
        .expect("create table");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'alpha')"
        )))
        .await
        .expect("insert row");

    provider
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin");
    let result = provider
        .execute(
            QueryRequest::new(format!("SELECT id, call FROM {table} WHERE id = 1"))
                .with_resolve_edit_target(true),
        )
        .await
        .expect("non-portal select inside transaction");
    assert!(
        matches!(result.editability, Editability::Unavailable(_)),
        "select inside transaction must not resolve editability: {:?}",
        result.editability
    );
    provider
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback");

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn autocommit_portal_respects_default_transaction_read_only() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let sequence = format!("kestrel_default_ro_seq_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!("CREATE SEQUENCE {sequence}")))
        .await
        .expect("create sequence");
    provider
        .execute(QueryRequest::new("SET default_transaction_read_only = on"))
        .await
        .expect("enable default transaction read-only");

    let outcome = provider
        .execute(QueryRequest::new(format!("SELECT nextval('{sequence}')")))
        .await;

    provider
        .execute(QueryRequest::new("SET default_transaction_read_only = off"))
        .await
        .expect("disable default transaction read-only");
    let _ = provider
        .execute(QueryRequest::new(format!(
            "DROP SEQUENCE IF EXISTS {sequence}"
        )))
        .await;

    assert!(
        matches!(outcome, Err(CoreError::ReadOnlyViolation(_))),
        "expected default_transaction_read_only to reject nextval, got {outcome:?}"
    );
}

async fn create_object_inspection_schema(provider: &PostgresProvider, schema: &str) {
    provider
        .execute(QueryRequest::new(format!("CREATE SCHEMA {schema}")))
        .await
        .expect("create schema");
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {schema}.parents (\
                 org_id int NOT NULL, \
                 id int NOT NULL, \
                 name text NOT NULL DEFAULT 'x', \
                 CONSTRAINT pk_parents PRIMARY KEY (org_id, id)\
             )"
        )))
        .await
        .expect("create parents");
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {schema}.children (\
                 org_id int NOT NULL, \
                 parent_id int NOT NULL, \
                 seq int NOT NULL, \
                 note text NULL, \
                 CONSTRAINT pk_children PRIMARY KEY (org_id, parent_id, seq), \
                 CONSTRAINT fk_children_parent FOREIGN KEY (org_id, parent_id) \
                     REFERENCES {schema}.parents (org_id, id)\
             )"
        )))
        .await
        .expect("create children");
    provider
        .execute(QueryRequest::new(format!(
            "CREATE INDEX idx_children_note ON {schema}.children (parent_id) INCLUDE (note)"
        )))
        .await
        .expect("create index");
    provider
        .execute(QueryRequest::new(format!(
            "INSERT INTO {schema}.parents (org_id, id, name) VALUES (1, 10, 'root')"
        )))
        .await
        .expect("insert parent");
    provider
        .execute(QueryRequest::new(format!("ANALYZE {schema}.parents")))
        .await
        .expect("analyze parents");
}

async fn drop_object_inspection_schema(provider: &PostgresProvider, schema: &str) {
    let _ = provider
        .execute(QueryRequest::new(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE"
        )))
        .await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn describes_objects_with_composite_keys_indexes_and_defaults() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let schema = format!("kestrel_obj_{}", unique_suffix());
    create_object_inspection_schema(&provider, &schema).await;

    let parents = provider
        .describe_object(&format!("{schema}.parents"))
        .await
        .expect("describe parents");
    assert_eq!(parents.schema, schema);
    assert_eq!(parents.name, "parents");
    assert_eq!(parents.kind, "table");
    assert_eq!(parents.row_estimate, Some(1));
    assert!(
        parents
            .columns
            .iter()
            .any(|column| column.name == "id" && column.is_pk)
    );
    assert!(
        parents
            .columns
            .iter()
            .any(|column| column.name == "name" && column.default.is_some())
    );
    assert!(parents.indexes.iter().any(|index| {
        index.name == "pk_parents" && index.primary && index.columns == vec!["org_id", "id"]
    }));
    let referenced_by = parents
        .referenced_by
        .iter()
        .find(|foreign_key| foreign_key.name == "fk_children_parent")
        .expect("incoming composite foreign key");
    assert_eq!(referenced_by.table, "children");
    assert_eq!(referenced_by.columns, vec!["org_id", "parent_id"]);
    assert_eq!(referenced_by.ref_columns, vec!["org_id", "id"]);

    let children = provider
        .describe_object(&format!("{schema}.children"))
        .await
        .expect("describe children");
    let outgoing = children
        .foreign_keys
        .iter()
        .find(|foreign_key| foreign_key.name == "fk_children_parent")
        .expect("outgoing composite foreign key");
    assert_eq!(outgoing.columns, vec!["org_id", "parent_id"]);
    assert_eq!(outgoing.ref_columns, vec!["org_id", "id"]);
    let index = children
        .indexes
        .iter()
        .find(|index| index.name == "idx_children_note")
        .expect("include index");
    assert_eq!(index.columns, vec!["parent_id"]);
    assert_eq!(index.included, vec!["note"]);

    assert!(matches!(
        provider.describe_object("").await,
        Err(CoreError::Query(_))
    ));
    assert!(matches!(
        provider.describe_object("bad name here").await,
        Err(CoreError::Query(_))
    ));
    assert!(matches!(
        provider.describe_object(&format!("{schema}.missing")).await,
        Err(CoreError::Query(_))
    ));

    drop_object_inspection_schema(&provider, &schema).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn loads_diagrams_for_schema_and_table_scopes() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let schema = format!("kestrel_diag_{}", unique_suffix());
    create_object_inspection_schema(&provider, &schema).await;

    let diagram = provider
        .load_diagram(DiagramScope::Schema(schema.clone()))
        .await
        .expect("schema diagram");
    assert_eq!(diagram.tables.len(), 2);
    assert!(!diagram.truncated);
    assert_eq!(diagram.relations.len(), 1);
    let relation = &diagram.relations[0];
    assert_eq!(relation.name, "fk_children_parent");
    assert_eq!(relation.from_table.name, "children");
    assert_eq!(relation.to_table.name, "parents");
    assert_eq!(relation.from_columns, vec!["org_id", "parent_id"]);
    assert_eq!(relation.to_columns, vec!["org_id", "id"]);

    let focus = provider
        .load_diagram(DiagramScope::Table(TableId {
            schema: schema.clone(),
            name: "children".to_string(),
        }))
        .await
        .expect("table diagram");
    assert_eq!(focus.tables.len(), 2);
    assert_eq!(focus.tables[0].id.name, "children");
    assert_eq!(focus.relations.len(), 1);
    let children = &focus.tables[0];
    assert!(
        children
            .columns
            .iter()
            .any(|column| column.name == "parent_id" && column.is_pk && column.is_fk)
    );

    let database = provider
        .load_diagram(DiagramScope::Database)
        .await
        .expect("database diagram");
    assert!(!database.tables.is_empty());

    assert!(matches!(
        provider
            .load_diagram(DiagramScope::Table(TableId {
                schema: schema.clone(),
                name: "missing".to_string(),
            }))
            .await,
        Err(CoreError::Query(_))
    ));

    drop_object_inspection_schema(&provider, &schema).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn sessions_isolate_set_temp_tables_and_open_transactions() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let provider = Arc::new(provider);
    let session_a = provider
        .clone()
        .open_session()
        .expect("postgres exposes per-tab sessions");
    let session_b = provider
        .clone()
        .open_session()
        .expect("postgres exposes per-tab sessions");

    session_a
        .execute(QueryRequest::new(
            "SET application_name = 'kestrel_session_a'",
        ))
        .await
        .expect("set application_name on session a");
    session_b
        .execute(QueryRequest::new(
            "SET application_name = 'kestrel_session_b'",
        ))
        .await
        .expect("set application_name on session b");
    let a_name = session_a
        .execute(QueryRequest::new("SHOW application_name"))
        .await
        .expect("show application_name on session a");
    let b_name = session_b
        .execute(QueryRequest::new("SHOW application_name"))
        .await
        .expect("show application_name on session b");
    assert_eq!(text(&a_name.rows[0][0]), "kestrel_session_a");
    assert_eq!(text(&b_name.rows[0][0]), "kestrel_session_b");

    session_a
        .execute(QueryRequest::new(
            "CREATE TEMP TABLE kestrel_session_only (id int)",
        ))
        .await
        .expect("create temp table on session a");
    session_a
        .execute(QueryRequest::new(
            "INSERT INTO kestrel_session_only VALUES (1)",
        ))
        .await
        .expect("insert into temp table on session a");
    let b_isolated = session_b
        .execute(QueryRequest::new("SELECT * FROM kestrel_session_only"))
        .await;
    assert!(
        matches!(b_isolated, Err(CoreError::Query(_))),
        "session a's temp table must not be visible to session b: {b_isolated:?}"
    );

    session_b
        .execute(QueryRequest::new(
            "CREATE TEMP TABLE kestrel_session_only (id int)",
        ))
        .await
        .expect("create same-named temp table on session b");
    session_b
        .execute(QueryRequest::new(
            "INSERT INTO kestrel_session_only VALUES (99)",
        ))
        .await
        .expect("insert into temp table on session b");

    session_a
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin transaction on session a");
    session_a
        .execute(QueryRequest::new(
            "INSERT INTO kestrel_session_only VALUES (2)",
        ))
        .await
        .expect("insert inside session a transaction");

    // Session b has no open transaction; rolling back there must not touch session a's work.
    session_b
        .execute(QueryRequest::new("ROLLBACK"))
        .await
        .expect("rollback outside a transaction only issues a warning");
    let a_count = session_a
        .execute(QueryRequest::new(
            "SELECT count(*) AS n FROM kestrel_session_only",
        ))
        .await
        .expect("count on session a");
    let b_count = session_b
        .execute(QueryRequest::new(
            "SELECT count(*) AS n FROM kestrel_session_only",
        ))
        .await
        .expect("count on session b");
    assert_eq!(a_count.rows[0][0], CellValue::Int(2));
    assert_eq!(b_count.rows[0][0], CellValue::Int(1));

    session_a
        .execute(QueryRequest::new("COMMIT"))
        .await
        .expect("commit transaction on session a");
    let a_after = session_a
        .execute(QueryRequest::new(
            "SELECT count(*) AS n FROM kestrel_session_only",
        ))
        .await
        .expect("count after commit on session a");
    assert_eq!(a_after.rows[0][0], CellValue::Int(2));

    drop(session_a);
    drop(session_b);
    provider.disconnect().await.expect("disconnect");
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn dropping_a_session_rolls_back_its_uncommitted_transaction() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let provider = Arc::new(provider);
    let table = format!("kestrel_session_drop_{}", unique_suffix());
    provider
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, name text NOT NULL)"
        )))
        .await
        .expect("create table");

    let session = provider
        .clone()
        .open_session()
        .expect("postgres exposes per-tab sessions");
    session
        .execute(QueryRequest::new("BEGIN"))
        .await
        .expect("begin transaction");
    session
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'uncommitted')"
        )))
        .await
        .expect("insert inside transaction");
    let inside = session
        .execute(QueryRequest::new(format!(
            "SELECT name FROM {table} WHERE id = 1"
        )))
        .await
        .expect("select inside transaction");
    assert_eq!(text(&inside.rows[0][0]), "uncommitted");

    drop(session);

    // The row lock must be released by rollback when the session connection drops.
    let mut inserted = false;
    let mut last_error = None;
    for _ in 0..100 {
        let request = QueryRequest::new(format!(
            "INSERT INTO {table} VALUES (1, 'committed-after-drop')"
        ))
        .with_timeout(Duration::from_secs(2));
        match provider.execute(request).await {
            Ok(_) => {
                inserted = true;
                break;
            }
            Err(CoreError::Query(message)) if message.contains("duplicate key") => {
                panic!("dropped session transaction was not rolled back: {message}");
            }
            Err(err) => last_error = Some(err),
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        inserted,
        "dropping the session did not release its transaction lock: {last_error:?}"
    );

    let after = provider
        .execute(QueryRequest::new(format!(
            "SELECT name FROM {table} WHERE id = 1"
        )))
        .await
        .expect("select after drop");
    assert_eq!(text(&after.rows[0][0]), "committed-after-drop");

    let _ = provider
        .execute(QueryRequest::new(format!("DROP TABLE IF EXISTS {table}")))
        .await;
    provider.disconnect().await.expect("disconnect");
}

#[tokio::test]
#[ignore = "requires KESTREL_TEST_POSTGRES_URL"]
async fn disconnect_closes_all_sessions() {
    let Some(provider) = connect(false).await else {
        eprintln!("skipping: KESTREL_TEST_POSTGRES_URL is not set");
        return;
    };
    let provider = Arc::new(provider);
    let session_a = provider
        .clone()
        .open_session()
        .expect("postgres exposes per-tab sessions");
    let session_b = provider
        .clone()
        .open_session()
        .expect("postgres exposes per-tab sessions");
    session_a
        .execute(QueryRequest::new("SELECT 1"))
        .await
        .expect("query on session a");
    session_b
        .execute(QueryRequest::new("SELECT 1"))
        .await
        .expect("query on session b");

    provider.disconnect().await.expect("disconnect");

    for session in [&session_a, &session_b] {
        assert!(matches!(
            session.execute(QueryRequest::new("SELECT 1")).await,
            Err(CoreError::Connection(_))
        ));
    }
    assert!(matches!(
        provider.execute(QueryRequest::new("SELECT 1")).await,
        Err(CoreError::Connection(_))
    ));
    assert!(matches!(
        provider.test_connection().await,
        Err(CoreError::Connection(_))
    ));
    let late = provider
        .clone()
        .open_session()
        .expect("opening a session stays lazy");
    assert!(matches!(
        late.execute(QueryRequest::new("SELECT 1")).await,
        Err(CoreError::Connection(_))
    ));
}
