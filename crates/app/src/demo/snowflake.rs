//! In-process Snowflake provider for the demo mode.

use std::sync::Arc;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, CellValue, ColumnMeta, ConnectionProfile, ConnectionProvider, CoreResult, Dialect,
    Environment, QueryRequest, SecretKey, SecretStore, ServiceKind, SqlProvider, TableRef,
    TabularResult, select_preview_dialect, sql_guard,
};
use uuid::Uuid;

/// Sample query run by `KESTREL_DEMO_VIEW=snowflake`.
pub const DEMO_QUERY: &str = "SELECT order_id, customer, amount, status, created_at \
                              FROM PUBLIC.ORDERS ORDER BY created_at DESC LIMIT 100";

const DEMO_DATABASE: &str = "ANALYTICS";
const DEMO_SCHEMA: &str = "PUBLIC";

struct DemoTable {
    name: &'static str,
    kind: &'static str,
    row_estimate: Option<u64>,
    columns: &'static [(&'static str, &'static str, bool)],
    rows: &'static [&'static [&'static str]],
}

const ORDER_COLUMNS: &[(&str, &str, bool)] = &[
    ("ORDER_ID", "NUMBER(38,0)", false),
    ("CUSTOMER", "VARCHAR(16777216)", false),
    ("AMOUNT", "NUMBER(18,2)", false),
    ("STATUS", "VARCHAR(16777216)", false),
    ("CREATED_AT", "TIMESTAMP_NTZ", false),
];

const ORDER_ROWS: &[&[&str]] = &[
    &[
        "1007",
        "Aurora Labs",
        "149.90",
        "shipped",
        "2026-12-30 09:42:00",
    ],
    &["1006", "Northwind", "89.00", "paid", "2026-12-30 09:31:08"],
    &["1005", "Contoso", "249.00", "paid", "2026-12-30 09:20:03"],
    &[
        "1004",
        "Fabrikam",
        "42.50",
        "pending",
        "2026-12-30 09:12:41",
    ],
];

const CUSTOMER_COLUMNS: &[(&str, &str, bool)] = &[
    ("CUSTOMER_ID", "NUMBER(38,0)", false),
    ("NAME", "VARCHAR(16777216)", false),
    ("COUNTRY", "VARCHAR(16777216)", true),
];

const CUSTOMER_ROWS: &[&[&str]] = &[
    &["1", "Aurora Labs", "US"],
    &["2", "Northwind", "CA"],
    &["3", "Contoso", "GB"],
];

const DAILY_METRICS_COLUMNS: &[(&str, &str, bool)] = &[
    ("DAY", "DATE", false),
    ("ORDERS", "NUMBER(38,0)", false),
    ("REVENUE", "NUMBER(18,2)", false),
];

const DAILY_METRIC_ROWS: &[&[&str]] = &[
    &["2026-12-30", "482", "12840.50"],
    &["2026-12-29", "467", "11920.00"],
];

const DEMO_TABLES: &[DemoTable] = &[
    DemoTable {
        name: "ORDERS",
        kind: "table",
        row_estimate: Some(4),
        columns: ORDER_COLUMNS,
        rows: ORDER_ROWS,
    },
    DemoTable {
        name: "CUSTOMERS",
        kind: "table",
        row_estimate: Some(3),
        columns: CUSTOMER_COLUMNS,
        rows: CUSTOMER_ROWS,
    },
    DemoTable {
        name: "DAILY_METRICS",
        kind: "view",
        row_estimate: Some(2),
        columns: DAILY_METRICS_COLUMNS,
        rows: DAILY_METRIC_ROWS,
    },
];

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
        .map(|row| {
            row.iter()
                .map(|cell| CellValue::text((*cell).to_string()))
                .collect()
        })
        .collect::<Vec<Vec<CellValue>>>();
    let limit = max_rows.unwrap_or(all_rows.len());
    let truncated = all_rows.len() > limit;
    let rows = all_rows.into_iter().take(limit).collect();
    let mut result = TabularResult::new(columns, rows);
    result.truncated = truncated;
    result
}

fn result_for_sql(sql: &str, max_rows: Option<usize>) -> CoreResult<TabularResult> {
    let lower = sql.to_ascii_lowercase();
    for table in DEMO_TABLES {
        if lower.contains(&table.name.to_ascii_lowercase()) {
            return Ok(table_result(table, max_rows));
        }
    }
    if lower.contains("select 1") {
        let columns = vec![ColumnMeta {
            name: "1".to_string(),
            type_name: Some("NUMBER(38,0)".to_string()),
            nullable: Some(false),
        }];
        return Ok(TabularResult::new(columns, vec![vec![CellValue::Int(1)]]));
    }
    Ok(TabularResult::empty())
}

struct DemoConnection {
    id: Uuid,
    read_only: bool,
}

#[async_trait]
impl ConnectionProvider for DemoConnection {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Snowflake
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
        Ok(vec![DEMO_DATABASE.to_string()])
    }

    async fn list_tables(&self, schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        if schema.is_some_and(|schema| {
            !schema.eq_ignore_ascii_case(DEMO_SCHEMA) && !schema.eq_ignore_ascii_case(DEMO_DATABASE)
        }) {
            return Ok(Vec::new());
        }
        Ok(DEMO_TABLES
            .iter()
            .map(|table| TableRef {
                schema: Some(DEMO_SCHEMA.to_string()),
                name: table.name.to_string(),
                kind: table.kind.to_string(),
                row_estimate: table.row_estimate,
            })
            .collect())
    }

    async fn describe_table(&self, table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        let Some(def) = DEMO_TABLES
            .iter()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(&table.name))
        else {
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
        sql_guard::enforce_dialect(&request, self.read_only, Dialect::Snowflake)?;
        result_for_sql(&request.sql, request.max_rows)
    }

    fn preview_sql(&self, table: &TableRef, limit: usize) -> String {
        select_preview_dialect(table, limit, Dialect::Snowflake)
    }
}

/// Factory for [`DemoConnection`].
#[derive(Default)]
pub struct DemoSnowflakeFactory;

#[async_trait]
impl kestrel_core::ProviderFactory for DemoSnowflakeFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Snowflake
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoConnection {
            id: profile.id,
            read_only: profile.read_only,
        }))
    }
}

/// The Snowflake profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "warehouse-dev",
        ServiceKind::Snowflake,
        Environment::Dev,
        "demo-account.snowflakecomputing.com",
        AuthMethod::Credentials {
            username: "KESTREL".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "KESTREL".to_string(),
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
    async fn demo_snowflake_lists_metadata_and_runs_queries() {
        let factory = DemoSnowflakeFactory;
        let profile = profile();
        let provider = factory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        assert_eq!(provider.kind(), ServiceKind::Snowflake);
        let sql = provider.clone().as_sql().expect("sql capability");
        assert_eq!(sql.list_databases().await.unwrap(), ["ANALYTICS"]);
        let tables = sql.list_tables(Some("PUBLIC")).await.unwrap();
        assert_eq!(tables.len(), 3);
        let view = tables
            .iter()
            .find(|table| table.name == "DAILY_METRICS")
            .expect("metrics view");
        assert_eq!(view.kind, "view");
        let result = sql
            .execute(QueryRequest::new(DEMO_QUERY).with_read_only(true))
            .await
            .unwrap();
        assert_eq!(result.rows.len(), ORDER_ROWS.len());
        let limited = sql
            .execute(QueryRequest::new(DEMO_QUERY).with_max_rows(2))
            .await
            .unwrap();
        assert_eq!(limited.rows.len(), 2);
        assert!(limited.truncated);
    }

    #[tokio::test]
    async fn demo_snowflake_enforces_read_only() {
        let profile = profile();
        let provider = DemoSnowflakeFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .unwrap();
        let sql = provider.as_sql().unwrap();
        let error = sql
            .execute(QueryRequest::new("DROP TABLE ORDERS").with_read_only(true))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            kestrel_core::CoreError::ReadOnlyViolation(_)
        ));
    }
}
