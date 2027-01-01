//! In-process ClickHouse provider for the demo mode.
//!
//! Answers explorer metadata and SQL console queries from a small deterministic dataset so the
//! ClickHouse connection can be inspected without a running server.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, CellValue, ColumnMeta, ConnectionProfile, ConnectionProvider, CoreResult, Dialect,
    Environment, QueryRequest, SecretKey, SecretStore, ServiceKind, SqlProvider, TableRef,
    TabularResult, select_preview_dialect, sql_guard,
};
use uuid::Uuid;

/// Sample query run by `KESTREL_DEMO_VIEW=clickhouse`.
pub const DEMO_QUERY: &str = "SELECT event_id, event_type, user_id, amount, created_at \
                              FROM analytics.events ORDER BY created_at DESC LIMIT 100";

const DEMO_DATABASE: &str = "analytics";
const DEMO_OTHER_DATABASE: &str = "default";

struct DemoTable {
    database: &'static str,
    name: &'static str,
    kind: &'static str,
    row_estimate: Option<u64>,
    columns: &'static [(&'static str, &'static str, bool)],
    rows: &'static [&'static [&'static str]],
}

const EVENTS_COLUMNS: &[(&str, &str, bool)] = &[
    ("event_id", "UInt64", false),
    ("event_type", "LowCardinality(String)", false),
    ("user_id", "UInt32", false),
    ("amount", "Decimal(18, 2)", false),
    ("created_at", "DateTime", false),
    ("metadata", "Nullable(String)", true),
    ("is_paid", "Bool", false),
];

const EVENT_ROWS: &[&[&str]] = &[
    &[
        "1007",
        "checkout",
        "2041",
        "149.90",
        "2026-12-30 09:42:00",
        "{\"coupon\":\"AUTUMN\"}",
        "true",
    ],
    &[
        "1006",
        "page_view",
        "2041",
        "0.00",
        "2026-12-30 09:40:12",
        "",
        "false",
    ],
    &[
        "1005",
        "signup",
        "3912",
        "0.00",
        "2026-12-30 09:35:45",
        "{\"plan\":\"starter\"}",
        "false",
    ],
    &[
        "1004",
        "checkout",
        "1188",
        "89.00",
        "2026-12-30 09:31:08",
        "",
        "true",
    ],
    &[
        "1003",
        "click",
        "3912",
        "0.00",
        "2026-12-30 09:28:19",
        "{\"campaign\":\"launch\"}",
        "false",
    ],
    &[
        "1002",
        "checkout",
        "2041",
        "249.00",
        "2026-12-30 09:20:03",
        "",
        "true",
    ],
    &[
        "1001",
        "page_view",
        "1188",
        "0.00",
        "2026-12-30 09:12:41",
        "",
        "false",
    ],
];

const SESSIONS_COLUMNS: &[(&str, &str, bool)] = &[
    ("session_id", "UUID", false),
    ("user_id", "UInt32", false),
    ("started_at", "DateTime", false),
    ("duration_seconds", "UInt32", false),
    ("country", "LowCardinality(String)", false),
];

const SESSION_ROWS: &[&[&str]] = &[
    &[
        "8f1d2c4a-7b01-4f3e-9c3d-2a1b0f9e8d71",
        "2041",
        "2026-12-30 09:18:40",
        "1420",
        "US",
    ],
    &[
        "3c9a6e21-4d52-4a9b-8c7e-11f2a3b4c5d6",
        "3912",
        "2026-12-30 09:25:12",
        "845",
        "DE",
    ],
    &[
        "a2b4c6d8-1e3f-4a5b-9c7d-0e1f2a3b4c5d",
        "1188",
        "2026-12-30 09:05:03",
        "2310",
        "GB",
    ],
];

const DAILY_METRICS_COLUMNS: &[(&str, &str, bool)] = &[
    ("day", "Date", false),
    ("events", "UInt64", false),
    ("revenue", "Decimal(18, 2)", false),
];

const DAILY_METRIC_ROWS: &[&[&str]] = &[
    &["2026-12-30", "48213", "12840.50"],
    &["2026-12-29", "46781", "11920.00"],
    &["2026-12-28", "43902", "10455.75"],
];

const DEMO_TABLES: &[DemoTable] = &[
    DemoTable {
        database: DEMO_DATABASE,
        name: "events",
        kind: "table",
        row_estimate: Some(7),
        columns: EVENTS_COLUMNS,
        rows: EVENT_ROWS,
    },
    DemoTable {
        database: DEMO_DATABASE,
        name: "sessions",
        kind: "table",
        row_estimate: Some(3),
        columns: SESSIONS_COLUMNS,
        rows: SESSION_ROWS,
    },
    DemoTable {
        database: DEMO_DATABASE,
        name: "daily_metrics",
        kind: "view",
        row_estimate: Some(3),
        columns: DAILY_METRICS_COLUMNS,
        rows: DAILY_METRIC_ROWS,
    },
];

fn demo_table(database: &str, name: &str) -> Option<&'static DemoTable> {
    DEMO_TABLES
        .iter()
        .find(|table| table.database == database && table.name == name)
}

fn table_result(table: &DemoTable, max_rows: Option<usize>) -> TabularResult {
    let columns = table
        .columns
        .iter()
        .map(|(name, type_name, nullable)| ColumnMeta {
            name: (*name).to_string(),
            type_name: Some((*type_name).to_string()),
            nullable: Some(*nullable),
        })
        .collect();
    let all_rows = table
        .rows
        .iter()
        .map(|row| row.iter().map(|cell| cell_value(cell)).collect())
        .collect::<Vec<Vec<CellValue>>>();
    let limit = max_rows.unwrap_or(all_rows.len());
    let truncated = all_rows.len() > limit;
    let rows = all_rows.into_iter().take(limit).collect();
    let mut result = TabularResult::new(columns, rows);
    result.truncated = truncated;
    result
}

fn cell_value(raw: &str) -> CellValue {
    if raw.is_empty() {
        CellValue::Null
    } else {
        CellValue::text(raw.to_string())
    }
}

fn result_for_sql(sql: &str, max_rows: Option<usize>) -> CoreResult<TabularResult> {
    let lower = sql.to_ascii_lowercase();
    for table in DEMO_TABLES {
        if lower.contains(table.name) {
            return Ok(table_result(table, max_rows));
        }
    }
    if lower.contains("select 1") {
        let columns = vec![ColumnMeta {
            name: "1".to_string(),
            type_name: Some("UInt8".to_string()),
            nullable: Some(false),
        }];
        let mut result = TabularResult::new(columns, vec![vec![CellValue::Int(1)]]);
        result.truncated = false;
        return Ok(result);
    }
    Ok(TabularResult::empty())
}

/// Connection provider that answers with the demo dataset.
struct DemoConnection {
    id: Uuid,
    read_only: bool,
    database: String,
}

#[async_trait]
impl ConnectionProvider for DemoConnection {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::ClickHouse
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for DemoConnection {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        Ok(vec![
            DEMO_DATABASE.to_string(),
            DEMO_OTHER_DATABASE.to_string(),
        ])
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        let database = schema.unwrap_or(self.database.as_str());
        Ok(DEMO_TABLES
            .iter()
            .filter(|table| table.database == database)
            .map(|table| TableRef {
                schema: Some(table.database.to_string()),
                name: table.name.to_string(),
                kind: table.kind.to_string(),
                row_estimate: table.row_estimate,
            })
            .collect())
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let database = table
            .schema
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(self.database.as_str());
        let Some(def) = demo_table(database, &table.name) else {
            return Ok(Vec::new());
        };
        Ok(def
            .columns
            .iter()
            .map(|(name, type_name, nullable)| ColumnMeta {
                name: (*name).to_string(),
                type_name: Some((*type_name).to_string()),
                nullable: Some(*nullable),
            })
            .collect())
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        sql_guard::enforce_dialect(&request, self.read_only, Dialect::ClickHouse)?;
        result_for_sql(&request.sql, request.max_rows)
    }

    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        select_preview_dialect(table, limit, Dialect::ClickHouse)
    }
}

/// Factory for [`DemoConnection`].
#[derive(Default)]
pub struct DemoClickHouseFactory;

#[async_trait]
impl kestrel_core::ProviderFactory for DemoClickHouseFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::ClickHouse
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        let database = profile
            .database
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| DEMO_DATABASE.to_string());
        Ok(Arc::new(DemoConnection {
            id: profile.id,
            read_only: profile.read_only,
            database,
        }))
    }
}

/// The ClickHouse profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "analytics-dev",
        ServiceKind::ClickHouse,
        Environment::Dev,
        "127.0.0.1",
        AuthMethod::Credentials {
            username: "default".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "default".to_string(),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some(DEMO_DATABASE.to_string());
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{InMemorySecretStore, ProviderFactory};

    #[tokio::test]
    async fn demo_clickhouse_lists_metadata_and_runs_queries() {
        let factory = DemoClickHouseFactory;
        let profile = profile();
        let provider = factory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        assert_eq!(provider.kind(), ServiceKind::ClickHouse);
        let sql = provider.clone().as_sql().expect("sql capability");

        let databases = sql.list_databases().await.unwrap();
        assert!(databases.contains(&"analytics".to_string()));

        let tables = sql.list_tables(Some("analytics")).await.unwrap();
        assert_eq!(tables.len(), 3);
        let view = tables
            .iter()
            .find(|table| table.name == "daily_metrics")
            .expect("metrics view");
        assert_eq!(view.kind, "view");

        let columns = sql.describe_table(view).await.unwrap();
        assert!(
            columns
                .iter()
                .any(|column| column.name == "revenue" && column.nullable == Some(false))
        );

        let result = sql
            .execute(QueryRequest::new(DEMO_QUERY).with_read_only(true))
            .await
            .unwrap();
        assert_eq!(result.rows.len(), EVENT_ROWS.len());
        assert!(!result.truncated);

        let limited = sql
            .execute(QueryRequest::new(DEMO_QUERY).with_max_rows(2))
            .await
            .unwrap();
        assert_eq!(limited.rows.len(), 2);
        assert!(limited.truncated);
    }

    #[tokio::test]
    async fn demo_clickhouse_enforces_read_only() {
        let factory = DemoClickHouseFactory;
        let profile = profile();
        let provider = factory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        let sql = provider.as_sql().unwrap();
        let error = sql
            .execute(QueryRequest::new("DROP TABLE events").with_read_only(true))
            .await
            .expect_err("write must be rejected");
        assert!(
            matches!(error, kestrel_core::CoreError::ReadOnlyViolation(_)),
            "{error}"
        );
    }
}
