//! Redis [`KeyValueProvider`](kestrel_core::KeyValueProvider) for Kestrel.
//!
//! The crate is split into small, independently tested pieces:
//!
//! - [`config`] turns a [`kestrel_core::ConnectionProfile`] into a `redis` endpoint, including
//!   the default logical database and password-only vs. Redis 6 ACL authentication.
//! - [`factory`] implements [`kestrel_core::ProviderFactory`] for [`kestrel_core::ServiceKind::Redis`].
//! - [`provider`] implements the connection, key/value and thin resource capabilities.
//! - [`value`] holds I/O-free helpers such as the `INFO keyspace` parser.
//!
//! Connections are plaintext only and the `redis` crate is compiled without TLS features; a
//! `rediss://` URL is rejected by the profile translation instead of being silently downgraded.

pub mod config;
pub mod factory;
pub mod provider;
pub mod value;

pub use config::{DEFAULT_DATABASES, DEFAULT_PORT, RedisAuth, RedisEndpoint, parse_database};
pub use factory::RedisProviderFactory;
pub use provider::RedisProvider;
pub use value::{DEFAULT_MAX_BYTES, parse_keyspace};

#[cfg(test)]
mod live_tests {
    use std::sync::Arc;

    use kestrel_core::{CellValue, ConnectionProvider, KvTtl, ResourceKind};
    use redis::ConnectionAddr;
    use uuid::Uuid;

    use crate::{RedisAuth, RedisEndpoint, RedisProvider};

    /// Live smoke test against a real Redis server.
    ///
    /// Run with `KESTREL_TEST_REDIS_URL=redis://localhost:6379/0 cargo test -p kestrel-provider-redis -- --ignored`.
    /// Credentials may be embedded in the URL (`redis://user:password@host:port/db`). The test
    /// seeds one key per Redis type under a unique prefix, exercises the provider against them and
    /// deletes everything afterwards. Seeded keys also get a 60 second expiry so a failed run does
    /// not leave data behind.
    #[tokio::test]
    #[ignore = "requires a live Redis server (set KESTREL_TEST_REDIS_URL)"]
    async fn live_redis_roundtrip() {
        let Ok(url) = std::env::var("KESTREL_TEST_REDIS_URL") else {
            return;
        };
        let url = url.trim().to_string();
        if url.is_empty() {
            return;
        }

        let client = redis::Client::open(url.as_str()).expect("valid KESTREL_TEST_REDIS_URL");
        let info = client.get_connection_info();
        let ConnectionAddr::Tcp(host, port) = info.addr() else {
            panic!("the live Redis test only supports TCP URLs");
        };
        let settings = info.redis_settings();
        let db = u32::try_from(settings.db().max(0)).unwrap_or(0);
        let endpoint = RedisEndpoint::new(
            host.clone(),
            *port,
            db,
            RedisAuth::new(
                settings.username().map(str::to_string),
                settings.password().map(str::to_string),
            ),
        );

        let provider = Arc::new(RedisProvider::new(Uuid::new_v4(), false, endpoint));
        provider.test_connection().await.expect("PING");

        let kv = provider.clone().as_kv().expect("key/value capability");
        let databases = kv.list_databases().await.expect("list databases");
        assert!(!databases.is_empty());
        assert!(databases.iter().any(|database| database.index == db));

        let prefix = format!("kestrel:live:test:{}", Uuid::new_v4());
        let string_key = format!("{prefix}:string");
        let hash_key = format!("{prefix}:hash");
        let list_key = format!("{prefix}:list");
        let set_key = format!("{prefix}:set");
        let zset_key = format!("{prefix}:zset");
        let stream_key = format!("{prefix}:stream");
        let binary_key = format!("{prefix}:binary");
        let keys = vec![
            string_key.clone(),
            hash_key.clone(),
            list_key.clone(),
            set_key.clone(),
            zset_key.clone(),
            stream_key.clone(),
            binary_key.clone(),
        ];

        // Seed non-string types directly through the driver; the provider reads them back below.
        let mut seed = client
            .get_multiplexed_async_connection()
            .await
            .expect("seed connection");
        let commands = [
            redis::cmd("HSET")
                .arg(&hash_key)
                .arg("field")
                .arg("value")
                .arg("count")
                .arg(2)
                .clone(),
            redis::cmd("RPUSH")
                .arg(&list_key)
                .arg("a")
                .arg("b")
                .arg("c")
                .clone(),
            redis::cmd("SADD").arg(&set_key).arg("member").clone(),
            redis::cmd("ZADD")
                .arg(&zset_key)
                .arg(1.5)
                .arg("one")
                .clone(),
            redis::cmd("XADD")
                .arg(&stream_key)
                .arg("*")
                .arg("field")
                .arg("value")
                .clone(),
            redis::cmd("SET")
                .arg(&binary_key)
                .arg(vec![0xff_u8, 0xfe])
                .clone(),
        ];
        for command in commands {
            let _: () = command.query_async(&mut seed).await.expect("seed command");
        }
        for key in &keys {
            let _: () = redis::cmd("EXPIRE")
                .arg(key)
                .arg(60)
                .query_async(&mut seed)
                .await
                .expect("EXPIRE");
        }

        kv.set(&string_key, "hello".to_string(), KvTtl::ExpireIn(60))
            .await
            .expect("SET");

        let value = kv
            .get(&string_key, None)
            .await
            .expect("GET")
            .expect("key exists");
        assert_eq!(value.value, CellValue::text("hello"));
        assert_eq!(value.type_name, "string");
        assert_eq!(value.size, Some(5));
        assert!(!value.truncated);
        assert!(value.ttl_secs.is_some_and(|ttl| ttl > 0));

        // `Keep` preserves the TTL, `Persist` removes it.
        kv.set(&string_key, "kept".to_string(), KvTtl::Keep)
            .await
            .expect("SET KEEPTTL");
        assert!(
            kv.get(&string_key, None)
                .await
                .expect("GET")
                .expect("key exists")
                .ttl_secs
                .is_some()
        );
        kv.set(&string_key, "persisted".to_string(), KvTtl::Persist)
            .await
            .expect("SET PERSIST");
        assert_eq!(
            kv.get(&string_key, None)
                .await
                .expect("GET")
                .expect("key exists")
                .ttl_secs,
            None
        );

        // Truncation is reported through `truncated`/`size`.
        let truncated = kv
            .get(&string_key, Some(3))
            .await
            .expect("GET capped")
            .expect("key exists");
        assert!(truncated.truncated);
        assert_eq!(truncated.size, Some(9));
        assert_eq!(truncated.value, CellValue::text("per"));

        let json = |value: &CellValue| -> serde_json::Value {
            serde_json::from_str(value.to_string().as_str()).expect("JSON collection value")
        };

        let hash = kv
            .get(&hash_key, None)
            .await
            .expect("GET hash")
            .expect("hash exists");
        assert_eq!(hash.type_name, "hash");
        assert_eq!(
            json(&hash.value),
            serde_json::json!({"count": "2", "field": "value"})
        );

        let list = kv
            .get(&list_key, None)
            .await
            .expect("GET list")
            .expect("list exists");
        assert_eq!(list.type_name, "list");
        assert_eq!(json(&list.value), serde_json::json!(["a", "b", "c"]));

        let set = kv
            .get(&set_key, None)
            .await
            .expect("GET set")
            .expect("set exists");
        assert_eq!(set.type_name, "set");
        assert_eq!(json(&set.value), serde_json::json!(["member"]));

        let zset = kv
            .get(&zset_key, None)
            .await
            .expect("GET zset")
            .expect("zset exists");
        assert_eq!(zset.type_name, "zset");
        assert_eq!(
            json(&zset.value),
            serde_json::json!([{"member": "one", "score": 1.5}])
        );

        let stream = kv
            .get(&stream_key, None)
            .await
            .expect("GET stream")
            .expect("stream exists");
        assert_eq!(stream.type_name, "stream");
        let entries = json(&stream.value);
        assert_eq!(entries[0]["fields"], serde_json::json!({"field": "value"}));

        let binary = kv
            .get(&binary_key, None)
            .await
            .expect("GET binary")
            .expect("binary exists");
        assert_eq!(binary.value, CellValue::Bytes(vec![0xff, 0xfe].into()));

        let page = kv
            .scan(&format!("{prefix}:*"), None, 100)
            .await
            .expect("SCAN");
        assert!(
            page.keys.iter().any(|scanned| scanned == &string_key),
            "SCAN must find the freshly written key"
        );

        let scoped = kv.for_database(db).await.expect("database handle");
        assert_eq!(
            scoped
                .get(&string_key, None)
                .await
                .expect("GET on database handle")
                .expect("key exists")
                .value,
            CellValue::text("persisted")
        );

        // `INFO keyspace` reports the keys written above, and the resource browser exposes the
        // database with the same count as detail.
        let databases = kv.list_databases().await.expect("list databases");
        let current = databases
            .iter()
            .find(|database| database.index == db)
            .expect("current database is listed");
        assert!(
            current.keys.unwrap_or(0) >= keys.len() as u64,
            "INFO keyspace must report the seeded keys"
        );

        let resources = provider.clone().as_resources().expect("resource browsing");
        let listed = resources
            .list(&ResourceKind::Other("Database".to_string()), None)
            .await
            .expect("list databases as resources");
        let reference = listed
            .iter()
            .find(|summary| summary.reference.name == format!("db{db}"))
            .expect("current database resource")
            .reference
            .clone();
        let inspected = resources
            .inspect(&reference)
            .await
            .expect("inspect database");
        assert!(
            inspected.describe.starts_with(&format!("db{db}:")),
            "unexpected INFO excerpt: {}",
            inspected.describe
        );

        let removed = kv.delete(&keys).await.expect("UNLINK");
        assert_eq!(removed, keys.len() as u64);
    }
}
