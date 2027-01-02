//! Opt-in live Snowflake checks.
//!
//! These tests are ignored by default and require the environment documented in
//! `docs/snowflake.md`. They only run read-only statements.

use std::env;
use std::fs;
use std::sync::Arc;

use kestrel_core::{
    AuthMethod, Environment, InMemorySecretStore, ProviderFactory, QueryRequest, SecretKey,
    SecretStore, ServiceKind, TlsMode,
};
use kestrel_provider_snowflake::SnowflakeProviderFactory;

fn live_env() -> Option<(String, String, String, Option<String>)> {
    let account = env::var("KESTREL_SNOWFLAKE_ACCOUNT").ok()?;
    let user = env::var("KESTREL_SNOWFLAKE_USER").ok()?;
    let key_path = env::var("KESTREL_SNOWFLAKE_PRIVATE_KEY_PATH").ok()?;
    let database = env::var("KESTREL_SNOWFLAKE_DATABASE").ok();
    Some((account, user, key_path, database))
}

async fn connect() -> Option<Arc<dyn kestrel_core::ConnectionProvider>> {
    let (account, user, key_path, database) = live_env()?;
    let pem = fs::read_to_string(&key_path).expect("read KESTREL_SNOWFLAKE_PRIVATE_KEY_PATH");
    let profile = {
        let mut profile = kestrel_core::ConnectionProfile::new(
            "snowflake-live",
            ServiceKind::Snowflake,
            Environment::Dev,
            account,
            AuthMethod::Credentials {
                username: user,
                secret_key: SecretKey::for_profile(uuid::Uuid::nil()),
            },
        );
        profile.auth = AuthMethod::Credentials {
            username: match &profile.auth {
                AuthMethod::Credentials { username, .. } => username.clone(),
                _ => unreachable!(),
            },
            secret_key: SecretKey::for_profile(profile.id),
        };
        profile.database = database.filter(|name| !name.trim().is_empty());
        profile.tls = TlsMode::VerifyFull;
        profile.read_only = true;
        profile
    };
    let secrets = InMemorySecretStore::new();
    secrets
        .set(profile.auth.secret_key().unwrap(), &pem)
        .unwrap();
    Some(
        SnowflakeProviderFactory
            .connect(&profile, Arc::new(secrets))
            .await
            .expect("connect to Snowflake"),
    )
}

#[tokio::test]
#[ignore = "requires live Snowflake credentials"]
async fn live_connection_explorer_and_select() {
    let Some(provider) = connect().await else {
        eprintln!("skipping: Snowflake live environment is not configured");
        return;
    };
    provider.test_connection().await.expect("test connection");
    let sql = provider.as_sql().expect("sql capability");
    let databases = sql.list_databases().await.expect("list databases");
    assert!(!databases.is_empty(), "expected at least one database");
    let tables = sql.list_tables(None).await.expect("list tables");
    if let Some(table) = tables.first() {
        let columns = sql.describe_table(table).await.expect("describe table");
        assert!(!columns.is_empty(), "expected columns for {}", table.name);
    }
    let result = sql
        .execute(QueryRequest::new("SELECT 1 AS N").with_read_only(true))
        .await
        .expect("select 1");
    assert_eq!(result.rows.len(), 1);
}

#[tokio::test]
#[ignore = "requires live Snowflake credentials"]
async fn live_read_only_guard_blocks_writes_before_network() {
    let Some(provider) = connect().await else {
        eprintln!("skipping: Snowflake live environment is not configured");
        return;
    };
    let sql = provider.as_sql().expect("sql capability");
    let error = sql
        .execute(QueryRequest::new("DROP TABLE IF EXISTS KESTREL_LIVE_TEST").with_read_only(true))
        .await
        .expect_err("read-only guard must reject DDL");
    assert!(matches!(
        error,
        kestrel_core::CoreError::ReadOnlyViolation(_)
    ));
}
