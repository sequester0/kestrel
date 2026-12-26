//! Live MySQL and MariaDB integration tests.
//!
//! These tests are ignored by default. Run them against a disposable database whose account may
//! create tables and views:
//!
//! ```text
//! KESTREL_MYSQL_URL='mysql://user:password@localhost:3306/database' \
//!   cargo test -p kestrel-provider-mysql --test live -- --ignored
//! ```

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kestrel_core::{
    AuthMethod, CancellationToken, CellValue, ConnectionProfile, ConnectionProvider, CoreError,
    CoreResult, Editability, Environment, InMemorySecretStore, ProviderFactory, QueryRequest,
    SecretKey, SecretStore, ServiceKind, SqlProvider, TableRef, TabularResult, TlsMode,
};
use kestrel_provider_mysql::MySqlProviderFactory;
use mysql_async::Opts;
use uuid::Uuid;

struct Live {
    connection: Arc<dyn ConnectionProvider>,
    sql: Arc<dyn SqlProvider>,
}

impl Live {
    async fn run(&self, sql: impl Into<String>) -> TabularResult {
        run(&self.sql, sql).await
    }
}

/// Connects through the production factory; `None` when no server is configured.
async fn try_connect(
    adjust: impl FnOnce(&mut ConnectionProfile),
) -> Option<CoreResult<Arc<dyn ConnectionProvider>>> {
    let Ok(url) = std::env::var("KESTREL_MYSQL_URL") else {
        eprintln!("skipping: KESTREL_MYSQL_URL is not set");
        return None;
    };
    let opts = Opts::from_url(&url).expect("KESTREL_MYSQL_URL must be a valid MySQL URL");
    let key = SecretKey::for_profile(Uuid::new_v4());
    let secrets = InMemorySecretStore::new();
    secrets
        .set(&key, opts.pass().unwrap_or_default())
        .expect("store password");
    let mut profile = ConnectionProfile::new(
        "live",
        ServiceKind::MySql,
        Environment::Dev,
        opts.ip_or_hostname(),
        AuthMethod::Credentials {
            username: opts.user().unwrap_or_default().to_string(),
            secret_key: key,
        },
    );
    profile.port = Some(opts.tcp_port());
    profile.database = opts.db_name().map(str::to_string);
    profile.read_only = false;
    adjust(&mut profile);
    Some(
        MySqlProviderFactory
            .connect(&profile, Arc::new(secrets))
            .await,
    )
}

async fn connect_with(adjust: impl FnOnce(&mut ConnectionProfile)) -> Option<Live> {
    let connection = try_connect(adjust)
        .await?
        .expect("failed to connect to KESTREL_MYSQL_URL");
    let sql = connection.clone().as_sql().expect("SQL capability");
    Some(Live { connection, sql })
}

async fn connect() -> Option<Live> {
    connect_with(|_| {}).await
}

async fn run(sql: &Arc<dyn SqlProvider>, text: impl Into<String>) -> TabularResult {
    let text = text.into();
    sql.execute(QueryRequest::new(text.clone()))
        .await
        .unwrap_or_else(|err| panic!("`{text}` failed: {err}"))
}

fn unique(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    format!("{prefix}_{}_{nanos}", std::process::id())
}

fn int(result: &TabularResult) -> i64 {
    match result.rows[0][0] {
        CellValue::Int(value) => value,
        ref other => panic!("expected an integer, got {other:?}"),
    }
}

fn text(value: &str) -> CellValue {
    CellValue::Text(value.into())
}

fn bytes(value: &[u8]) -> CellValue {
    CellValue::Bytes(value.into())
}

/// Creates a table holding the numbers `1..=rows`.
async fn numbers_table(live: &Live, rows: usize) -> String {
    let table = unique("numbers");
    live.run(format!(
        "CREATE TABLE {table} (id INT PRIMARY KEY) ENGINE=InnoDB"
    ))
    .await;
    let values: Vec<String> = (1..=rows).map(|id| format!("({id})")).collect();
    live.run(format!("INSERT INTO {table} VALUES {}", values.join(",")))
        .await;
    table
}

/// Number of statements on the server that contain `marker`, other than the counting one.
async fn running(live: &Live, marker: &str) -> i64 {
    int(&live
        .run(format!(
            "SELECT COUNT(*) FROM information_schema.processlist \
             WHERE info LIKE '%{marker}%' AND id <> CONNECTION_ID()"
        ))
        .await)
}

async fn wait_until_running(live: &Live, marker: &str) {
    for _ in 0..100 {
        if running(live, marker).await == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the statement marked {marker} did not start");
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn connects_and_decodes_values() {
    let Some(live) = connect().await else { return };
    live.connection.test_connection().await.expect("ping");

    let table = unique("types");
    live.run(format!(
        "CREATE TABLE {table} (
             small TINYINT NOT NULL, big BIGINT UNSIGNED, padded INT(5) ZEROFILL,
             price DECIMAL(30,10), ratio DOUBLE, flags BIT(10), born DATE, seen DATETIME(3),
             name VARCHAR(20) CHARACTER SET utf8mb4, note TEXT CHARACTER SET utf8mb4,
             raw VARBINARY(10), data BLOB, doc JSON, kind ENUM('a','b'), place POINT, missing INT
         )"
    ))
    .await;
    live.run(format!(
        "INSERT INTO {table} VALUES (-5, 18446744073709551615, 42, 12345678901234567890.0123456789,
             1.5, b'1000000001', '2026-12-26', '2026-12-26 10:20:30.125', 'Ayşe 🦅', 'not',
             x'00ff', x'0102', '{{\"a\": 1}}', 'b', POINT(1, 2), NULL)"
    ))
    .await;

    let result = live.run(format!("SELECT * FROM {table}")).await;
    let names: Vec<&str> = result
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect();
    assert_eq!(names[..3], ["small", "big", "padded"]);
    assert_eq!(result.columns[0].nullable, Some(false));
    assert_eq!(result.columns[1].nullable, Some(true));
    let types: Vec<&str> = result
        .columns
        .iter()
        .filter_map(|column| column.type_name.as_deref())
        .collect();
    assert_eq!(types[0], "TINYINT");
    assert_eq!(types[1], "BIGINT UNSIGNED");
    assert_eq!(
        types[7..12],
        ["DATETIME", "VARCHAR", "TEXT", "VARBINARY", "BLOB"]
    );
    assert_eq!(types[13..15], ["ENUM", "GEOMETRY"]);

    let row = &result.rows[0];
    assert_eq!(row[0], CellValue::Int(-5));
    assert_eq!(row[1], text("18446744073709551615"));
    assert_eq!(row[2], text("00042"));
    assert_eq!(row[3], text("12345678901234567890.0123456789"));
    assert_eq!(row[4], CellValue::Float(1.5));
    assert_eq!(row[5], CellValue::Int(513));
    assert_eq!(row[6], text("2026-12-26"));
    assert_eq!(row[7], text("2026-12-26 10:20:30.125"));
    assert_eq!(row[8], text("Ayşe 🦅"));
    assert_eq!(row[9], text("not"));
    assert_eq!(row[10], bytes(&[0x00, 0xff]));
    assert_eq!(row[11], bytes(&[0x01, 0x02]));
    assert_eq!(row[12], text("{\"a\": 1}"));
    assert_eq!(row[13], text("b"));
    assert!(matches!(row[14], CellValue::Bytes(_)));
    assert_eq!(row[15], CellValue::Null);

    live.run(format!("DROP TABLE {table}")).await;
    live.connection.disconnect().await.expect("disconnect");
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn lists_databases_tables_and_columns() {
    let Some(live) = connect().await else { return };
    let current = match &live.run("SELECT DATABASE()").await.rows[0][0] {
        CellValue::Text(name) => name.to_string(),
        other => panic!("the URL must name a database, got {other:?}"),
    };

    let databases = live.sql.list_databases().await.expect("list databases");
    let position = |name: &str| databases.iter().position(|database| database == name);
    assert!(
        position(&current).expect("current database")
            < position("information_schema").expect("system database")
    );

    // Quoting, reserved words and non-ASCII names must survive the round trip.
    let table = format!("{} şema`x", unique("order"));
    let quoted = format!("`{}`", table.replace('`', "``"));
    let view = unique("view");
    live.run(format!(
        "CREATE TABLE {quoted} (`select` INT UNSIGNED NOT NULL, name VARCHAR(30))"
    ))
    .await;
    live.run(format!("INSERT INTO {quoted} VALUES (7, 'x')"))
        .await;
    live.run(format!("CREATE VIEW {view} AS SELECT name FROM {quoted}"))
        .await;

    for schema in [None, Some(current.as_str())] {
        let tables = live.sql.list_tables(schema).await.expect("list tables");
        let kind = |name: &str| {
            let found = tables.iter().find(|entry| entry.name == name);
            found.map(|entry| entry.kind.clone()).expect("listed")
        };
        assert_eq!(kind(&table), "table");
        assert_eq!(kind(&view), "view");
        assert!(tables.iter().all(|entry| entry.schema.is_none()));
    }
    let system = live
        .sql
        .list_tables(Some("information_schema"))
        .await
        .expect("list system views");
    assert!(
        system
            .iter()
            .any(|entry| entry.name.eq_ignore_ascii_case("tables"))
    );

    let columns = live
        .sql
        .describe_table(&TableRef::new(&table))
        .await
        .expect("describe table");
    assert_eq!(columns.len(), 2);
    assert_eq!(columns[0].name, "select");
    let type_name = columns[0].type_name.as_deref().expect("type name");
    assert!(type_name.starts_with("int") && type_name.ends_with("unsigned"));
    assert_eq!(columns[0].nullable, Some(false));
    assert_eq!(columns[1].type_name.as_deref(), Some("varchar(30)"));
    assert_eq!(columns[1].nullable, Some(true));

    let preview = live.sql.preview_sql(&TableRef::new(&table), 5);
    assert_eq!(live.run(preview).await.rows[0][0], CellValue::Int(7));

    live.run(format!("DROP VIEW {view}")).await;
    live.run(format!("DROP TABLE {quoted}")).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn starts_in_the_first_database_when_none_is_configured() {
    let Some(live) = connect_with(|profile| profile.database = None).await else {
        return;
    };
    let first = live.sql.list_databases().await.expect("list databases")[0].clone();
    assert_eq!(live.run("SELECT DATABASE()").await.rows[0][0], text(&first));
    live.sql.list_tables(None).await.expect("list tables");
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn row_limit_truncates_without_changing_results() {
    let Some(live) = connect().await else { return };
    let table = numbers_table(&live, 50).await;
    let limited = |sql: String| {
        let request = QueryRequest::new(sql).with_max_rows(10);
        async { live.sql.execute(request).await.expect("limited query") }
    };

    let result = limited(format!("SELECT id FROM {table}")).await;
    assert_eq!(result.row_count(), 10);
    assert!(result.truncated);
    let result = limited(format!("SELECT id FROM {table} LIMIT 10")).await;
    assert_eq!(result.row_count(), 10);
    assert!(!result.truncated);

    // The limit applies to the outer result only.
    for (sql, expected) in [
        (
            format!("SELECT COUNT(*) FROM (SELECT id FROM {table}) t"),
            50,
        ),
        (
            format!(
                "SELECT COUNT(*) FROM (SELECT id FROM {table} UNION ALL SELECT id FROM {table}) t"
            ),
            100,
        ),
        (
            format!("WITH t AS (SELECT id FROM {table}) SELECT SUM(id) DIV 1 FROM t"),
            1275,
        ),
        (
            format!("SELECT COUNT(*) FROM {table} WHERE id IN (SELECT id FROM {table})"),
            50,
        ),
    ] {
        assert_eq!(int(&limited(sql.clone()).await), expected, "{sql}");
    }

    // The session keeps the limit the user chose, and a smaller one still wins.
    live.run("SET SESSION sql_select_limit = 3").await;
    let result = limited(format!("SELECT id FROM {table}")).await;
    assert_eq!(result.row_count(), 3);
    assert!(!result.truncated);
    assert_eq!(int(&live.run("SELECT @@SESSION.sql_select_limit").await), 3);

    live.run(format!("DROP TABLE {table}")).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn scripts_report_rows_errors_and_affected_counts() {
    let Some(live) = connect().await else { return };
    let table = numbers_table(&live, 5).await;

    let result = live
        .run(format!(
            "UPDATE {table} SET id = id + 10 WHERE id > 3; -- done"
        ))
        .await;
    assert_eq!(result.rows_affected, Some(2));
    assert!(result.columns.is_empty());
    // Nothing may run between two console statements that would reset this.
    assert_eq!(int(&live.run("SELECT ROW_COUNT()").await), 2);

    let result = live
        .run(format!(
            "DELETE FROM {table} WHERE id = 1; SELECT 7 AS n; SELECT 8"
        ))
        .await;
    assert_eq!(result.columns[0].name, "n");
    assert_eq!(result.rows, vec![vec![CellValue::Int(7)]]);

    // An empty result still has columns.
    let result = live
        .run(format!("SELECT id FROM {table} WHERE id = 99"))
        .await;
    assert_eq!(result.columns.len(), 1);
    assert_eq!(result.row_count(), 0);
    assert_eq!(live.run("-- nothing to run").await, TabularResult::empty());

    for sql in ["SELEC 1", "SELECT 1; SELEC 2"] {
        match live.sql.execute(QueryRequest::new(sql)).await {
            Err(CoreError::Query(message)) => assert!(message.contains("1064"), "{message}"),
            other => panic!("expected a syntax error, got {other:?}"),
        }
    }
    let request = QueryRequest::new("SELECT 1").with_resolve_edit_target(true);
    let result = live.sql.execute(request).await.expect("after errors");
    assert!(matches!(result.editability, Editability::Unavailable(_)));

    live.run(format!("DROP TABLE {table}")).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn read_only_connections_read_but_never_write() {
    let Some(writer) = connect().await else {
        return;
    };
    let table = numbers_table(&writer, 3).await;
    let Some(live) = connect_with(|profile| profile.read_only = true).await else {
        return;
    };
    assert!(live.connection.read_only());

    assert_eq!(
        int(&live.run(format!("SELECT COUNT(*) FROM {table}")).await),
        3
    );
    live.run("SHOW TABLES").await;
    live.run(format!("SHOW CREATE TABLE {table}")).await;
    live.run(format!("DESCRIBE {table}")).await;
    live.run(format!("EXPLAIN SELECT * FROM {table}")).await;
    live.sql.list_tables(None).await.expect("list tables");

    for sql in [
        format!("DELETE FROM {table}"),
        format!("SELECT 1; DELETE FROM {table}"),
        format!("/*!50000 DELETE FROM {table} */"),
        format!("SELECT 5--1; DELETE FROM {table}"),
        format!("SELECT * FROM {table} FOR UPDATE"),
        format!("SELECT * FROM {table} WHERE id > 1.0FOR UPDATE"),
        "SELECT 1.0INTO @x".to_string(),
        "SELECT .5INTO @x".to_string(),
        "SELECT 1e1INTO @x".to_string(),
        "SELECT GET_LOCK('kestrel', 0)".to_string(),
        format!("DROP TABLE {table}"),
        "SET SESSION TRANSACTION READ WRITE".to_string(),
        "COMMIT".to_string(),
    ] {
        let result = live.sql.execute(QueryRequest::new(sql.clone())).await;
        assert!(
            matches!(result, Err(CoreError::ReadOnlyViolation(_))),
            "`{sql}` returned {result:?}"
        );
    }

    assert_eq!(
        int(&writer.run(format!("SELECT COUNT(*) FROM {table}")).await),
        3
    );
    writer.run(format!("DROP TABLE {table}")).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn one_off_read_only_requests_keep_the_open_transaction() {
    let Some(live) = connect().await else { return };
    let table = numbers_table(&live, 3).await;

    live.run("START TRANSACTION").await;
    live.run(format!("DELETE FROM {table}")).await;
    let count = format!("SELECT COUNT(*) FROM {table}");
    let request = QueryRequest::new(count.clone()).with_read_only(true);
    // The separate connection does not see the uncommitted delete.
    assert_eq!(int(&live.sql.execute(request).await.expect("read")), 3);
    let request = QueryRequest::new(format!("DELETE FROM {table}")).with_read_only(true);
    assert!(matches!(
        live.sql.execute(request).await,
        Err(CoreError::ReadOnlyViolation(_))
    ));
    assert_eq!(int(&live.run(count.clone()).await), 0);
    live.run("ROLLBACK").await;
    assert_eq!(int(&live.run(count).await), 3);

    live.run(format!("DROP TABLE {table}")).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn cancel_and_timeout_stop_the_server_and_keep_the_session() {
    let Some(live) = connect().await else { return };
    let Some(observer) = connect().await else {
        return;
    };
    let table = numbers_table(&live, 3).await;
    let connection_id = int(&live.run("SELECT CONNECTION_ID()").await);
    live.run("START TRANSACTION").await;
    live.run(format!("DELETE FROM {table} WHERE id = 1")).await;

    for (index, cancelled) in [true, false, true].into_iter().enumerate() {
        let marker = unique(&format!("stop{index}"));
        let sql = format!("SELECT /* {marker} */ id, SLEEP(20) FROM {table}");
        let started = Instant::now();
        let result = if cancelled {
            let token = CancellationToken::new();
            let request = QueryRequest::new(sql).with_cancel(token.clone());
            let stop = async {
                wait_until_running(&observer, &marker).await;
                token.cancel();
            };
            tokio::join!(live.sql.execute(request), stop).0
        } else {
            let request = QueryRequest::new(sql).with_timeout(Duration::from_millis(500));
            live.sql.execute(request).await
        };
        match (cancelled, result) {
            (true, Err(CoreError::Cancelled)) | (false, Err(CoreError::Timeout)) => {}
            (_, other) => panic!("unexpected outcome {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(running(&observer, &marker).await, 0);

        // Same connection, transaction still open, next statement unaffected.
        assert_eq!(
            int(&live.run("SELECT CONNECTION_ID()").await),
            connection_id
        );
        let count = format!("SELECT COUNT(*) FROM {table}");
        assert_eq!(int(&live.run(count.clone()).await), 2);
        assert_eq!(int(&observer.run(count).await), 3);
    }
    live.run("ROLLBACK").await;

    let token = CancellationToken::new();
    token.cancel();
    let request = QueryRequest::new("SELECT 1").with_cancel(token);
    assert!(matches!(
        live.sql.execute(request).await,
        Err(CoreError::Cancelled)
    ));
    live.run(format!("DROP TABLE {table}")).await;
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn sessions_are_isolated() {
    let Some(live) = connect().await else { return };
    let first = live.sql.clone().open_session().expect("session");
    let second = live.sql.clone().open_session().expect("session");

    run(&first, "SET @value = 1").await;
    run(&first, "CREATE TEMPORARY TABLE scratch (id INT)").await;
    assert_eq!(
        run(&second, "SELECT @value").await.rows[0][0],
        CellValue::Null
    );
    let request = QueryRequest::new("SELECT * FROM scratch");
    assert!(second.execute(request).await.is_err());
    assert_eq!(int(&run(&first, "SELECT COUNT(*) FROM scratch").await), 0);
    assert_ne!(
        int(&run(&first, "SELECT CONNECTION_ID()").await),
        int(&run(&second, "SELECT CONNECTION_ID()").await)
    );
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn lost_connections_are_replaced() {
    let Some(live) = connect().await else { return };
    let Some(observer) = connect().await else {
        return;
    };

    // A killed console session is reported once, because its transaction is gone.
    let id = int(&live.run("SELECT CONNECTION_ID()").await);
    observer.run(format!("KILL CONNECTION {id}")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(matches!(
        live.sql.execute(QueryRequest::new("SELECT 1")).await,
        Err(CoreError::Connection(_))
    ));
    assert_ne!(int(&live.run("SELECT CONNECTION_ID()").await), id);
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn disconnect_stops_running_queries() {
    let Some(live) = connect().await else { return };
    let Some(observer) = connect().await else {
        return;
    };
    let marker = unique("disconnect");
    let request = QueryRequest::new(format!("SELECT /* {marker} */ SLEEP(20)"));

    let started = Instant::now();
    let stop = async {
        wait_until_running(&observer, &marker).await;
        live.connection.disconnect().await.expect("disconnect");
    };
    let (result, ()) = tokio::join!(live.sql.execute(request), stop);
    assert!(matches!(result, Err(CoreError::Connection(_))));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(running(&observer, &marker).await, 0);
    for result in [
        live.connection.test_connection().await,
        live.sql.list_databases().await.map(|_| ()),
        live.sql
            .execute(QueryRequest::new("SELECT 1"))
            .await
            .map(|_| ()),
    ] {
        assert!(matches!(result, Err(CoreError::Connection(_))));
    }
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL and a server with a self-signed certificate"]
async fn tls_modes_are_honored() {
    for (mode, encrypted) in [
        (TlsMode::Disable, false),
        (TlsMode::Prefer, true),
        (TlsMode::Require, true),
    ] {
        let Some(live) = connect_with(|profile| profile.tls = mode).await else {
            return;
        };
        let status = live.run("SHOW SESSION STATUS LIKE 'Ssl_cipher'").await;
        assert_eq!(status.rows[0][1] != text(""), encrypted, "{mode:?}");
    }
    let Some(result) = try_connect(|profile| profile.tls = TlsMode::VerifyFull).await else {
        return;
    };
    match result {
        Err(CoreError::Connection(message)) => {
            assert!(message.contains("certificate"), "{message}");
        }
        Err(err) => panic!("expected a certificate error, got {err}"),
        Ok(_) => panic!("a self-signed certificate must be rejected"),
    }
}

#[tokio::test]
#[ignore = "requires KESTREL_MYSQL_URL"]
async fn wrong_credentials_are_an_authentication_error() {
    let Some(result) = try_connect(|profile| {
        profile.auth = AuthMethod::Credentials {
            username: "kestrel_no_such_user".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        };
    })
    .await
    else {
        return;
    };
    match result {
        Err(CoreError::Auth(_)) => {}
        Err(err) => panic!("expected an authentication error, got {err}"),
        Ok(_) => panic!("an unknown user must be rejected"),
    }
}
