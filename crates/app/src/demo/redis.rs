//! Demo Redis dataset and provider factory.
//!
//! The demo serves one logical database with a realistic mix of string, hash, list, set and zset
//! keys. The seeded profile is production-like and therefore read-only, so the Save and Delete
//! controls stay visibly disabled while every read path works.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, CellValue, ConnectionProfile, ConnectionProvider, CoreError, CoreResult,
    Environment, KeyScanPage, KeyValueProvider, KvDatabase, KvTtl, KvValue, ProviderFactory,
    ResourceDetail, ResourceKind, ResourceProvider, ResourceRef, ResourceSummary, SecretKey,
    SecretStore, ServiceKind, StatusLevel, ensure_writable,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// Number of logical databases reported by the demo server.
const DATABASE_COUNT: u32 = 16;

/// Label of the thin resource browser kind.
const DATABASE_LABEL: &str = "Database";

/// Default maximum byte length returned for a string value.
const DEFAULT_MAX_BYTES: usize = 1_048_576;

static ROOT_KINDS: LazyLock<Vec<ResourceKind>> =
    LazyLock::new(|| vec![ResourceKind::Other(DATABASE_LABEL.to_string())]);

/// Value stored under one demo key.
#[derive(Debug, Clone)]
enum EntryKind {
    String(String),
    Hash(BTreeMap<String, String>),
    List(Vec<String>),
    Set(BTreeSet<String>),
    ZSet(Vec<(String, f64)>),
}

impl EntryKind {
    fn type_name(&self) -> &'static str {
        match self {
            Self::String(_) => "string",
            Self::Hash(_) => "hash",
            Self::List(_) => "list",
            Self::Set(_) => "set",
            Self::ZSet(_) => "zset",
        }
    }

    fn render_json(&self) -> CoreResult<String> {
        let value = match self {
            Self::String(value) => Value::String(value.clone()),
            Self::Hash(fields) => {
                let mut object = Map::with_capacity(fields.len());
                for (field, value) in fields {
                    object.insert(field.clone(), Value::String(value.clone()));
                }
                Value::Object(object)
            }
            Self::List(members) => Value::Array(
                members
                    .iter()
                    .map(|member| Value::String(member.clone()))
                    .collect(),
            ),
            Self::Set(members) => Value::Array(
                members
                    .iter()
                    .map(|member| Value::String(member.clone()))
                    .collect(),
            ),
            Self::ZSet(members) => Value::Array(
                members
                    .iter()
                    .map(|(member, score)| {
                        json!({
                            "member": member,
                            "score": score,
                        })
                    })
                    .collect(),
            ),
        };
        Ok(serde_json::to_string_pretty(&value)?)
    }
}

/// One key/value entry with its optional expiry.
#[derive(Debug, Clone)]
struct Entry {
    kind: EntryKind,
    ttl_secs: Option<i64>,
}

impl Entry {
    fn string(value: impl Into<String>) -> Self {
        Self {
            kind: EntryKind::String(value.into()),
            ttl_secs: None,
        }
    }

    fn with_ttl(mut self, ttl_secs: i64) -> Self {
        self.ttl_secs = Some(ttl_secs);
        self
    }

    fn collection(kind: EntryKind) -> Self {
        Self {
            kind,
            ttl_secs: None,
        }
    }
}

/// In-memory state shared by every database handle of one connection.
#[derive(Debug)]
struct DemoRedisState {
    databases: BTreeMap<u32, BTreeMap<String, Entry>>,
}

impl DemoRedisState {
    fn seeded() -> Self {
        let mut databases = BTreeMap::new();
        databases.insert(0, seed_db0());
        Self { databases }
    }
}

fn seed_db0() -> BTreeMap<String, Entry> {
    const NAMES: [&str; 8] = [
        "Ayla", "Bora", "Ceren", "Deniz", "Emre", "Funda", "Gizem", "Harun",
    ];
    const ROLES: [&str; 4] = ["player", "player", "moderator", "admin"];
    const PRODUCTS: [&str; 10] = [
        "medkit",
        "plasma-cell",
        "ore",
        "data-shard",
        "turret-kit",
        "shield-cell",
        "engine-core",
        "scanner",
        "cargo-crate",
        "beacon",
    ];
    const REGIONS: [&str; 4] = ["eu", "us", "ap", "tr"];

    let mut keys = BTreeMap::new();

    // 24 JSON strings under user:*.
    for index in 0..24_i64 {
        let id = 1_001 + index;
        let name = NAMES[index as usize % NAMES.len()];
        let value = json!({
            "id": id,
            "username": format!("{}{}", name.to_lowercase(), id),
            "display_name": name,
            "email": format!("{}{}@example.test", name.to_lowercase(), id),
            "role": (ROLES[index as usize % ROLES.len()]),
            "level": 12 + index % 38,
            "verified": index % 3 != 0,
            "created_at": format!("2026-{:02}-{:02}T08:00:00Z", 1 + index % 11, 1 + index % 27),
        });
        keys.insert(format!("user:{id}"), Entry::string(value.to_string()));
    }

    // 2 hashes and 1 set under user:*.
    for id in [1_001_i64, 1_002] {
        let mut fields = BTreeMap::new();
        fields.insert("theme".to_string(), "dark".to_string());
        fields.insert("language".to_string(), "tr-TR".to_string());
        fields.insert("notifications".to_string(), "email,push".to_string());
        fields.insert("timezone".to_string(), "Europe/Istanbul".to_string());
        keys.insert(
            format!("user:settings:{id}"),
            Entry::collection(EntryKind::Hash(fields)),
        );
    }
    keys.insert(
        "user:online".to_string(),
        Entry::collection(EntryKind::Set(BTreeSet::from([
            "1001".to_string(),
            "1003".to_string(),
            "1007".to_string(),
            "1012".to_string(),
            "1018".to_string(),
        ]))),
    );

    // 36 session JSON strings with TTLs under session:*.
    for index in 0..36_i64 {
        let token = format!("{:016x}", 0x5f3a_0000_u64 + index as u64 * 0x9e37);
        let value = json!({
            "session_id": token,
            "user_id": 1_001 + index % 24,
            "ip": format!("10.24.{}.{}", index % 8, 10 + index % 200),
            "user_agent": "Kestrel/1.0",
            "mfa": index % 4 == 0,
            "issued_at": format!("2026-12-14T{:02}:{:02}:00Z", 8 + index % 4, index * 7 % 60),
        });
        keys.insert(
            format!("session:{token}"),
            Entry::string(value.to_string()).with_ttl(300 + (index * 137) % 3_300),
        );
    }

    // 20 cached product JSON strings under cache:*.
    for index in 0..20_i64 {
        let id = 2_000 + index;
        let product = PRODUCTS[index as usize % PRODUCTS.len()];
        let value = json!({
            "id": id,
            "sku": format!("SKU-{id}"),
            "name": product,
            "price": 49.9 + (index as f64) * 12.25,
            "stock": 10 + (index * 17) % 240,
            "currency": "TRY",
            "category": (["supplies", "materials", "equipment"][index as usize % 3]),
        });
        keys.insert(
            format!("cache:product:{id}"),
            Entry::string(value.to_string()),
        );
    }

    // 4 feature flag hashes under cache:*.
    for (index, region) in REGIONS.iter().enumerate() {
        let mut fields = BTreeMap::new();
        fields.insert("checkout_v2".to_string(), (index % 2 == 0).to_string());
        fields.insert("search_ranking".to_string(), (index % 2 == 1).to_string());
        fields.insert("new_pricing".to_string(), "false".to_string());
        keys.insert(
            format!("cache:feature-flags:{region}"),
            Entry::collection(EntryKind::Hash(fields)),
        );
    }

    // 4 recent-order lists under cache:*.
    for (index, region) in REGIONS.iter().enumerate() {
        let mut members = Vec::new();
        for offset in 0..8_i64 {
            members.push(format!("ord_{}", 100_000 + index as i64 * 100 + offset));
        }
        keys.insert(
            format!("cache:recent-orders:{region}"),
            Entry::collection(EntryKind::List(members)),
        );
    }

    // 4 experiment sets under cache:*.
    for index in 0..4 {
        let members: BTreeSet<String> = (0..7)
            .map(|offset| format!("user:{}", 1_001 + index * 7 + offset))
            .collect();
        keys.insert(
            format!("cache:ab-experiment:{}", index + 1),
            Entry::collection(EntryKind::Set(members)),
        );
    }

    // 4 leaderboard zsets under cache:*.
    for (index, category) in ["supplies", "materials", "equipment", "collectibles"]
        .iter()
        .enumerate()
    {
        let members: Vec<(String, f64)> = PRODUCTS
            .iter()
            .take(6)
            .enumerate()
            .map(|(offset, product)| {
                (
                    format!("{product}:{}", index + 1),
                    120.0 - offset as f64 * 13.5 + index as f64,
                )
            })
            .collect();
        keys.insert(
            format!("cache:top-products:{category}"),
            Entry::collection(EntryKind::ZSet(members)),
        );
    }

    // 20 rate counters with TTLs and one zset under rate:*.
    for index in 0..20_i64 {
        keys.insert(
            format!("rate:api:{}", 1_001 + index),
            Entry::string((120 + (index * 37) % 880).to_string()).with_ttl(45 + index * 7),
        );
    }
    let endpoints = [
        ("/v1/orders", 842.5),
        ("/v1/payments", 611.0),
        ("/health/ready", 430.25),
        ("/v1/users", 318.75),
        ("/v1/catalog", 254.0),
    ];
    keys.insert(
        "rate:top-endpoints".to_string(),
        Entry::collection(EntryKind::ZSet(
            endpoints
                .iter()
                .map(|(endpoint, score)| ((*endpoint).to_string(), *score))
                .collect(),
        ))
        .with_ttl(30),
    );

    keys
}

/// Lock helper that ignores poisoning; the demo state is a plain data structure.
fn lock_state(state: &Mutex<DemoRedisState>) -> std::sync::MutexGuard<'_, DemoRedisState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Parses a scan cursor into a sorted-key offset.
fn parse_cursor(cursor: Option<&str>) -> CoreResult<usize> {
    let Some(cursor) = cursor.map(str::trim).filter(|cursor| !cursor.is_empty()) else {
        return Ok(0);
    };
    cursor
        .parse::<usize>()
        .map_err(|_| CoreError::Provider(format!("invalid Redis scan cursor `{cursor}`")))
}

/// Glob matching used by [`KeyValueProvider::scan`].
///
/// Supports `*`, `?`, backslash escapes and simple `[...]` character classes so demo scans behave
/// like Redis `MATCH` for the patterns the UI can produce.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut memo = vec![vec![None; text.len() + 1]; pattern.len() + 1];

    fn matches(
        pattern: &[char],
        text: &[char],
        pi: usize,
        ti: usize,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(result) = memo[pi][ti] {
            return result;
        }
        let result = if pi == pattern.len() {
            ti == text.len()
        } else {
            match pattern[pi] {
                '*' => {
                    (ti <= text.len() && matches(pattern, text, pi + 1, ti, memo))
                        || (ti < text.len() && matches(pattern, text, pi, ti + 1, memo))
                }
                '?' => ti < text.len() && matches(pattern, text, pi + 1, ti + 1, memo),
                '\\' => {
                    let next = pattern.get(pi + 1).copied().unwrap_or('\\');
                    ti < text.len()
                        && text[ti] == next
                        && matches(pattern, text, pi + 2, ti + 1, memo)
                }
                '[' => {
                    if let Some((end, class_matches)) =
                        match_class(pattern, pi, text.get(ti).copied())
                    {
                        class_matches
                            && ti < text.len()
                            && matches(pattern, text, end + 1, ti + 1, memo)
                    } else {
                        ti < text.len()
                            && text[ti] == '['
                            && matches(pattern, text, pi + 1, ti + 1, memo)
                    }
                }
                literal => {
                    ti < text.len()
                        && text[ti] == literal
                        && matches(pattern, text, pi + 1, ti + 1, memo)
                }
            }
        };
        memo[pi][ti] = Some(result);
        result
    }

    matches(&pattern, &text, 0, 0, &mut memo)
}

/// Evaluates a `[...]` class starting at `start`, returning the closing index and whether
/// `candidate` belongs to the class.
fn match_class(pattern: &[char], start: usize, candidate: Option<char>) -> Option<(usize, bool)> {
    let mut end = start + 1;
    let mut negated = false;
    if pattern.get(end) == Some(&'^') {
        negated = true;
        end += 1;
    }
    let mut matched = false;
    let mut first = true;
    while end < pattern.len() {
        let ch = pattern[end];
        if ch == ']' && !first {
            let result = if negated { !matched } else { matched };
            return Some((end, result));
        }
        first = false;
        let next = pattern.get(end + 1).copied();
        if next == Some('-')
            && let Some(range_end) = pattern.get(end + 2).copied()
            && range_end != ']'
        {
            if let Some(candidate) = candidate
                && candidate >= ch
                && candidate <= range_end
            {
                matched = true;
            }
            end += 3;
        } else {
            if candidate == Some(ch) {
                matched = true;
            }
            end += 1;
        }
    }
    None
}

/// Demo Redis connection.
struct DemoRedisConnection {
    id: Uuid,
    read_only: bool,
    db: u32,
    state: Arc<Mutex<DemoRedisState>>,
}

impl DemoRedisConnection {
    fn with_database(&self, db: u32) -> Self {
        Self {
            id: self.id,
            read_only: self.read_only,
            db,
            state: Arc::clone(&self.state),
        }
    }
}

#[async_trait]
impl ConnectionProvider for DemoRedisConnection {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Redis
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

    fn as_kv(self: Arc<Self>) -> Option<Arc<dyn KeyValueProvider>> {
        Some(self)
    }

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }
}

#[async_trait]
impl KeyValueProvider for DemoRedisConnection {
    async fn list_databases(&self) -> CoreResult<Vec<KvDatabase>> {
        let state = lock_state(&self.state);
        Ok((0..DATABASE_COUNT)
            .map(|index| {
                let count = state
                    .databases
                    .get(&index)
                    .map(|keys| keys.len() as u64)
                    .unwrap_or(0);
                KvDatabase {
                    index,
                    keys: (count > 0).then_some(count),
                }
            })
            .collect())
    }

    async fn for_database(&self, index: u32) -> CoreResult<Arc<dyn KeyValueProvider>> {
        Ok(Arc::new(self.with_database(index)))
    }

    async fn scan(
        &self,
        pattern: &str,
        cursor: Option<String>,
        limit: usize,
    ) -> CoreResult<KeyScanPage> {
        let start = parse_cursor(cursor.as_deref())?;
        let pattern = pattern.trim();
        let pattern = if pattern.is_empty() { "*" } else { pattern };
        let count = limit.clamp(1, 10_000);

        let state = lock_state(&self.state);
        let keys: Vec<&String> = state
            .databases
            .get(&self.db)
            .into_iter()
            .flat_map(|keys| keys.keys())
            .filter(|key| glob_matches(pattern, key))
            .collect();

        if start >= keys.len() {
            return Ok(KeyScanPage {
                keys: Vec::new(),
                cursor: None,
            });
        }
        let end = (start + count).min(keys.len());
        let page = keys[start..end].iter().map(|key| (*key).clone()).collect();
        let next = (end < keys.len()).then(|| end.to_string());
        Ok(KeyScanPage {
            keys: page,
            cursor: next,
        })
    }

    async fn get(&self, key: &str, max_bytes: Option<usize>) -> CoreResult<Option<KvValue>> {
        let state = lock_state(&self.state);
        let Some(entry) = state.databases.get(&self.db).and_then(|keys| keys.get(key)) else {
            return Ok(None);
        };

        let type_name = entry.kind.type_name().to_string();
        let (value, truncated, size) = match &entry.kind {
            EntryKind::String(text) => {
                let bytes = text.as_bytes();
                let cap = max_bytes.unwrap_or(DEFAULT_MAX_BYTES).max(1);
                if cap < bytes.len() {
                    let slice = &bytes[..cap];
                    let value = match std::str::from_utf8(slice) {
                        Ok(prefix) => CellValue::text(prefix),
                        Err(_) => CellValue::Bytes(Arc::from(slice)),
                    };
                    (value, true, Some(bytes.len() as u64))
                } else {
                    (
                        CellValue::text(text.clone()),
                        false,
                        Some(bytes.len() as u64),
                    )
                }
            }
            _ => (CellValue::text(entry.kind.render_json()?), false, None),
        };

        Ok(Some(KvValue {
            value,
            ttl_secs: entry.ttl_secs,
            type_name,
            truncated,
            size,
            item_count: None,
        }))
    }

    async fn set(&self, key: &str, value: String, ttl: KvTtl) -> CoreResult<()> {
        ensure_writable(self.read_only)?;

        let mut state = lock_state(&self.state);
        let database = state.databases.entry(self.db).or_default();
        let existing = database.get(key);
        if existing.is_some_and(|entry| !matches!(entry.kind, EntryKind::String(_))) {
            return Err(CoreError::Unsupported(
                "only string keys can be written through the key/value editor",
            ));
        }
        let current_ttl = existing.and_then(|entry| entry.ttl_secs);
        let ttl_secs = match ttl {
            KvTtl::Keep => current_ttl,
            KvTtl::Persist | KvTtl::ExpireIn(0) => None,
            KvTtl::ExpireIn(secs) => Some(i64::try_from(secs).unwrap_or(i64::MAX)),
        };
        database.insert(
            key.to_string(),
            Entry {
                kind: EntryKind::String(value),
                ttl_secs,
            },
        );
        Ok(())
    }

    async fn delete(&self, keys: &[String]) -> CoreResult<u64> {
        ensure_writable(self.read_only)?;
        if keys.is_empty() {
            return Ok(0);
        }
        let mut state = lock_state(&self.state);
        let Some(database) = state.databases.get_mut(&self.db) else {
            return Ok(0);
        };
        let mut removed = 0_u64;
        for key in keys {
            if database.remove(key).is_some() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[async_trait]
impl ResourceProvider for DemoRedisConnection {
    fn root_kinds(&self) -> &[ResourceKind] {
        ROOT_KINDS.as_slice()
    }

    fn child_kinds(&self, _parent: &ResourceKind) -> &[ResourceKind] {
        &[]
    }

    async fn list(
        &self,
        kind: &ResourceKind,
        _namespace: Option<&str>,
    ) -> CoreResult<Vec<ResourceSummary>> {
        if kind != &ResourceKind::Other(DATABASE_LABEL.to_string()) {
            return Ok(Vec::new());
        }

        let databases = KeyValueProvider::list_databases(self).await?;
        Ok(databases
            .into_iter()
            .map(|database| ResourceSummary {
                reference: ResourceRef {
                    kind: ResourceKind::Other(DATABASE_LABEL.to_string()),
                    namespace: None,
                    name: format!("db{}", database.index),
                },
                status: None,
                level: StatusLevel::Ok,
                detail: Some(match database.keys {
                    Some(1) => "1 key".to_string(),
                    Some(keys) => format!("{keys} keys"),
                    None => "key count unavailable".to_string(),
                }),
                age: None,
                containers: Vec::new(),
            })
            .collect())
    }

    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
        if reference.kind != ResourceKind::Other(DATABASE_LABEL.to_string()) {
            return Err(CoreError::Unsupported(
                "Redis only exposes database resources for inspection",
            ));
        }
        let index = reference
            .name
            .strip_prefix("db")
            .and_then(|index| index.parse::<u32>().ok())
            .ok_or_else(|| {
                CoreError::Provider(format!(
                    "invalid Redis database reference `{}`",
                    reference.name
                ))
            })?;

        let state = lock_state(&self.state);
        let keys = state.databases.get(&index);
        let count = keys.map(BTreeMap::len).unwrap_or(0);
        let expiring = keys
            .map(|keys| {
                keys.values()
                    .filter(|entry| entry.ttl_secs.is_some())
                    .count()
            })
            .unwrap_or(0);
        let describe = if count == 0 {
            format!("db{index} has no keys")
        } else {
            format!("db{index}:keys={count},expires={expiring},avg_ttl=0")
        };

        Ok(ResourceDetail {
            yaml: format!("database: {index}\n"),
            describe,
        })
    }
}

/// Factory for the in-process demo Redis server.
pub struct DemoRedisFactory;

#[async_trait]
impl ProviderFactory for DemoRedisFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Redis
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoRedisConnection {
            id: profile.id,
            read_only: profile.read_only,
            db: 0,
            state: Arc::new(Mutex::new(DemoRedisState::seeded())),
        }))
    }
}

/// The Redis profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "cache-prod",
        ServiceKind::Redis,
        Environment::Prod,
        "redis.prod.internal",
        AuthMethod::Credentials {
            username: "default".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "default".to_string(),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some("0".to_string());
    profile.read_only = true;
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{InMemorySecretStore, ProviderFactory};

    async fn connect(read_only: bool) -> Arc<dyn ConnectionProvider> {
        let mut profile = profile();
        profile.read_only = read_only;
        DemoRedisFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("demo connect")
    }

    #[test]
    fn seeded_keys_cover_prefixes_and_all_types() {
        let state = DemoRedisState::seeded();
        let keys = state.databases.get(&0).expect("db0");
        assert!((115..=125).contains(&keys.len()), "keys: {}", keys.len());
        for prefix in ["user:", "session:", "cache:", "rate:"] {
            assert!(
                keys.keys().any(|key| key.starts_with(prefix)),
                "missing {prefix} keys"
            );
        }
        let mut types = BTreeSet::new();
        for entry in keys.values() {
            types.insert(entry.kind.type_name());
        }
        for expected in ["string", "hash", "list", "set", "zset"] {
            assert!(types.contains(expected), "missing type {expected}");
        }
        assert!(keys.values().any(|entry| entry.ttl_secs.is_some()));
    }

    #[test]
    fn glob_matcher_supports_wildcards_and_classes() {
        assert!(glob_matches("user:*", "user:1001"));
        assert!(!glob_matches("user:*", "cache:product:2000"));
        assert!(glob_matches("cache:product:200?", "cache:product:2005"));
        assert!(glob_matches("rate:api:10[0-2]1", "rate:api:1011"));
        assert!(!glob_matches("rate:api:10[0-2]1", "rate:api:1031"));
        assert!(glob_matches("literal\\*", "literal*"));
    }

    #[tokio::test]
    async fn cache_prod_profile_is_read_only_and_rejects_writes() {
        let profile = profile();
        assert_eq!(profile.name, "cache-prod");
        assert_eq!(profile.environment, Environment::Prod);
        assert!(profile.read_only);
        assert!(profile.validate().is_ok());

        let provider = connect(profile.read_only).await;
        assert!(provider.read_only());
        let kv = provider.clone().as_kv().expect("kv");
        let err = kv
            .set("user:1001", "{}".to_string(), KvTtl::Persist)
            .await
            .expect_err("read-only set must fail");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
        let err = kv
            .delete(&["user:1001".to_string()])
            .await
            .expect_err("read-only delete must fail");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn scan_get_and_pagination_work() {
        let provider = connect(true).await;
        let kv = provider.clone().as_kv().expect("kv");
        let databases = kv.list_databases().await.unwrap();
        assert_eq!(databases.len(), DATABASE_COUNT as usize);
        assert!(databases[0].keys.unwrap_or(0) >= 115);

        let page = kv.scan("user:*", None, 10).await.unwrap();
        assert_eq!(page.keys.len(), 10);
        let cursor = page.cursor.expect("more user keys");
        let next = kv.scan("user:*", Some(cursor), 100).await.unwrap();
        assert!(next.cursor.is_none());
        assert!(next.keys.iter().all(|key| key.starts_with("user:")));

        let value = kv.get("user:1001", None).await.unwrap().expect("user");
        assert_eq!(value.type_name, "string");
        let json: Value = serde_json::from_str(&value.value.to_string()).unwrap();
        assert_eq!(json["id"], 1001);

        let hash = kv
            .get("user:settings:1001", None)
            .await
            .unwrap()
            .expect("hash");
        assert_eq!(hash.type_name, "hash");
        let json: Value = serde_json::from_str(&hash.value.to_string()).unwrap();
        assert_eq!(json["theme"], "dark");

        let zset = kv
            .get("rate:top-endpoints", None)
            .await
            .unwrap()
            .expect("zset");
        assert_eq!(zset.type_name, "zset");
        assert!(zset.ttl_secs.is_some());

        let scoped = kv.for_database(1).await.unwrap();
        assert!(scoped.scan("*", None, 10).await.unwrap().keys.is_empty());
    }

    #[tokio::test]
    async fn writable_connection_sets_deletes_and_respects_ttl() {
        let provider = connect(false).await;
        let kv = provider.clone().as_kv().expect("kv");
        kv.set("demo:new", "{\"ok\":true}".to_string(), KvTtl::ExpireIn(90))
            .await
            .unwrap();
        let value = kv.get("demo:new", None).await.unwrap().expect("new");
        assert_eq!(value.ttl_secs, Some(90));
        assert_eq!(value.size, Some(11));

        kv.set("demo:new", "changed".to_string(), KvTtl::Keep)
            .await
            .unwrap();
        let value = kv.get("demo:new", None).await.unwrap().expect("new");
        assert_eq!(value.ttl_secs, Some(90));

        kv.set("demo:new", "changed".to_string(), KvTtl::Persist)
            .await
            .unwrap();
        let value = kv.get("demo:new", None).await.unwrap().expect("new");
        assert_eq!(value.ttl_secs, None);

        let truncated = kv.get("demo:new", Some(3)).await.unwrap().expect("new");
        assert!(truncated.truncated);
        assert_eq!(truncated.size, Some(7));
        assert_eq!(truncated.value, CellValue::text("cha"));

        let removed = kv.delete(&["demo:new".to_string()]).await.unwrap();
        assert_eq!(removed, 1);
        assert!(kv.get("demo:new", None).await.unwrap().is_none());

        let err = kv
            .set("user:settings:1001", "x".to_string(), KvTtl::Persist)
            .await
            .expect_err("hash cannot be overwritten");
        assert!(matches!(err, CoreError::Unsupported(_)));
    }

    #[tokio::test]
    async fn resource_browser_lists_and_inspects_databases() {
        let provider = connect(true).await;
        let resources = provider.clone().as_resources().expect("resources");
        assert_eq!(
            resources.root_kinds(),
            &[ResourceKind::Other("Database".to_string())]
        );
        let databases = resources
            .list(&ResourceKind::Other("Database".to_string()), None)
            .await
            .unwrap();
        assert_eq!(databases.len(), DATABASE_COUNT as usize);
        let db0 = databases
            .iter()
            .find(|summary| summary.reference.name == "db0")
            .expect("db0");
        let detail = resources.inspect(&db0.reference).await.unwrap();
        assert_eq!(detail.yaml, "database: 0\n");
        assert!(detail.describe.starts_with("db0:keys="));
    }
}
