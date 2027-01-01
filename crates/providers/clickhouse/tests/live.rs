//! Opt-in integration tests against a real ClickHouse HTTP server.
//!
//! Start a test server (for example with podman), then run:
//!
//! ```sh
//! KESTREL_CLICKHOUSE_URL=http://127.0.0.1:18123 \
//! KESTREL_CLICKHOUSE_USER=default \
//! KESTREL_CLICKHOUSE_PASSWORD= \
//! KESTREL_CLICKHOUSE_DATABASE=default \
//! cargo test -p kestrel-provider-clickhouse --test live -- --ignored
//! ```

use std::sync::Arc;
use std::time::Duration;

use kestrel_core::{
    AuthMethod, CancellationToken, CellValue, ConnectionProfile, ConnectionProvider, CoreError,
    Environment, InMemorySecretStore, ProviderFactory, QueryRequest, SecretKey, SecretStore,
    ServiceKind, SqlProvider, TlsMode,
};
use kestrel_provider_clickhouse::ClickHouseProviderFactory;
use uuid::Uuid;

fn live_profile() -> Option<(ConnectionProfile, Arc<InMemorySecretStore>)> {
    let host = std::env::var("KESTREL_CLICKHOUSE_URL").ok()?;
    let username =
        std::env::var("KESTREL_CLICKHOUSE_USER").unwrap_or_else(|_| "default".to_string());
    let password = std::env::var("KESTREL_CLICKHOUSE_PASSWORD").unwrap_or_default();
    let database =
        std::env::var("KESTREL_CLICKHOUSE_DATABASE").unwrap_or_else(|_| "default".to_string());

    let id = Uuid::new_v4();
    let mut profile = ConnectionProfile::new(
        "live-clickhouse",
        ServiceKind::ClickHouse,
        Environment::Test,
        host,
        AuthMethod::Credentials {
            username: username.clone(),
            secret_key: SecretKey::for_profile(id),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username,
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some(database);
    profile.tls = TlsMode::Prefer;

    let secrets = InMemorySecretStore::new();
    if !password.is_empty()
        && let Some(key) = profile.auth.secret_key()
    {
        secrets.set(key, &password).expect("store test password");
    }
    Some((profile, Arc::new(secrets)))
}

async fn connect(read_only: bool) -> (Arc<dyn ConnectionProvider>, SqlProviderHandle) {
    let (mut profile, secrets) =
        live_profile().expect("set KESTREL_CLICKHOUSE_URL to run live ClickHouse tests");
    profile.read_only = read_only;
    let provider = ClickHouseProviderFactory
        .connect(&profile, secrets)
        .await
        .expect("connect to ClickHouse");
    let sql = provider.clone().as_sql().expect("sql capability");
    (provider, SqlProviderHandle(sql))
}

struct SqlProviderHandle(Arc<dyn SqlProvider>);

impl std::ops::Deref for SqlProviderHandle {
    type Target = Arc<dyn SqlProvider>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

fn cell_text(cell: &CellValue) -> String {
    cell.to_string()
}

#[tokio::test]
#[ignore = "requires a live ClickHouse server via KESTREL_CLICKHOUSE_URL"]
async fn live_connection_metadata_and_guards() {
    let (provider, sql) = connect(true).await;
    provider.test_connection().await.expect("test connection");

    let databases = sql.list_databases().await.expect("list databases");
    assert!(
        databases.contains(&"system".to_string()),
        "expected system database, got {databases:?}"
    );

    let tables = sql.list_tables(Some("system")).await.expect("list tables");
    assert!(
        tables.iter().any(|table| table.name == "tables"),
        "{tables:?}"
    );

    let system_tables = tables
        .iter()
        .find(|table| table.name == "tables")
        .expect("system.tables");
    let columns = sql
        .describe_table(system_tables)
        .await
        .expect("describe system.tables");
    assert!(
        columns.iter().any(|column| column.name == "name"),
        "{columns:?}"
    );

    let readonly = sql
        .execute(
            QueryRequest::new("SELECT getSetting('readonly') AS readonly").with_read_only(true),
        )
        .await
        .expect("readonly setting");
    let readonly = cell_text(&readonly.rows[0][0]);
    assert!(matches!(readonly.as_str(), "1" | "2"), "{readonly}");
    if !provider.read_only() {
        panic!("expected a read-only provider");
    }

    let write_error = sql
        .execute(
            QueryRequest::new("INSERT INTO system.nonexistent VALUES (1)").with_read_only(true),
        )
        .await
        .expect_err("read-only connection must reject writes");
    assert!(
        matches!(write_error, CoreError::ReadOnlyViolation(_)),
        "{write_error}"
    );

    let format_error = sql
        .execute(QueryRequest::new("SELECT 1 FORMAT JSON").with_read_only(true))
        .await
        .expect_err("explicit FORMAT must be rejected");
    assert!(
        matches!(format_error, CoreError::Unsupported(_)),
        "{format_error}"
    );

    let multi_error = sql
        .execute(QueryRequest::new("SELECT 1; SELECT 2").with_read_only(true))
        .await
        .expect_err("multi-statement requests must be rejected");
    assert!(
        matches!(multi_error, CoreError::Unsupported(_)),
        "{multi_error}"
    );
}

#[tokio::test]
#[ignore = "requires a live ClickHouse server via KESTREL_CLICKHOUSE_URL"]
async fn live_seeds_types_decodes_and_limits_rows() {
    let (_, writable) = connect(false).await;
    let table = format!("live_types_{}", Uuid::new_v4().simple());

    writable
        .execute(QueryRequest::new(format!(
            "CREATE TABLE {table} (\
             id UInt64, \
             name String, \
             score Nullable(Float64), \
             active Bool, \
             created_at DateTime, \
             day Date, \
             tags Array(String), \
             amount Decimal(10, 2), \
             note Nullable(String)\
             ) ENGINE = Memory"
        )))
        .await
        .expect("create table");

    writable
        .execute(QueryRequest::new(format!(
            "INSERT INTO {table} VALUES \
             (1, 'alpha', 1.5, true, '2026-12-30 10:00:00', '2026-12-30', ['a', 'b'], 12.50, NULL), \
             (2, 'beta', NULL, false, '2026-12-29 09:00:00', '2026-12-29', [], -3.25, 'note')"
        )))
        .await
        .expect("insert rows");

    let (_, sql) = connect(true).await;
    let query = format!(
        "SELECT id, name, score, active, created_at, day, tags, amount, note \
         FROM {table} ORDER BY id"
    );
    let result = sql
        .execute(QueryRequest::new(query.clone()).with_read_only(true))
        .await
        .expect("select rows");
    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.columns.len(), 9);
    assert_eq!(cell_text(&result.rows[0][0]), "1");
    assert_eq!(cell_text(&result.rows[0][1]), "alpha");
    assert_eq!(cell_text(&result.rows[0][2]), "1.5");
    assert_eq!(cell_text(&result.rows[0][3]), "true");
    assert!(matches!(result.rows[1][2], CellValue::Null));
    assert_eq!(cell_text(&result.rows[1][3]), "false");
    assert_eq!(cell_text(&result.rows[1][8]), "note");
    assert_eq!(result.columns[0].type_name.as_deref(), Some("UInt64"));
    assert_eq!(result.columns[2].nullable, Some(true));
    assert_eq!(result.columns[3].nullable, Some(false));

    let limited = sql
        .execute(
            QueryRequest::new(query)
                .with_read_only(true)
                .with_max_rows(1),
        )
        .await
        .expect("limited select");
    assert_eq!(limited.rows.len(), 1);
    assert!(limited.truncated);

    writable
        .execute(QueryRequest::new(format!("DROP TABLE {table}")))
        .await
        .expect("drop table");
}

#[tokio::test]
#[ignore = "requires a live ClickHouse server via KESTREL_CLICKHOUSE_URL"]
async fn live_timeout_cancellation_and_disconnect() {
    let (provider, sql) = connect(true).await;

    let timeout = sql
        .execute(
            QueryRequest::new("SELECT sleep(3)")
                .with_read_only(true)
                .with_timeout(Duration::from_millis(300)),
        )
        .await
        .expect_err("sleep must time out");
    assert!(matches!(timeout, CoreError::Timeout), "{timeout}");

    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel_clone.cancel();
    });
    let cancelled = sql
        .execute(
            QueryRequest::new("SELECT sleep(3)")
                .with_read_only(true)
                .with_cancel(cancel),
        )
        .await
        .expect_err("sleep must be cancelled");
    handle.await.unwrap();
    assert!(matches!(cancelled, CoreError::Cancelled), "{cancelled}");

    provider.disconnect().await.expect("disconnect");
    let closed = sql
        .execute(QueryRequest::new("SELECT 1").with_read_only(true))
        .await
        .expect_err("queries after disconnect must fail");
    assert!(matches!(closed, CoreError::Connection(_)), "{closed}");
}
