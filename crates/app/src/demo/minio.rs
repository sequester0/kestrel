//! Demo MinIO object storage with nested prefixes, previewable objects and uploads.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, Environment,
    ObjectData, ObjectEntry, ObjectStorageProvider, ProviderFactory, ResourceDetail, ResourceKind,
    ResourceProvider, ResourceRef, ResourceSummary, SecretKey, SecretStore, ServiceKind,
    StatusLevel, ensure_writable,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Label of the thin resource browser kind.
const BUCKET_LABEL: &str = "Bucket";

/// Maximum object size accepted by the in-memory upload endpoint.
const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Timestamp assigned to seeded and uploaded demo objects.
const DEMO_MODIFIED: &str = "2026-12-14T09:30:00Z";

static ROOT_KINDS: LazyLock<Vec<ResourceKind>> =
    LazyLock::new(|| vec![ResourceKind::Other(BUCKET_LABEL.to_string())]);

/// One stored object.
#[derive(Debug, Clone)]
struct DemoObject {
    bytes: Vec<u8>,
    content_type: String,
    modified: String,
}

/// One demo bucket.
#[derive(Debug, Default)]
struct DemoBucket {
    objects: BTreeMap<String, DemoObject>,
}

impl DemoBucket {
    fn insert(&mut self, key: &str, content_type: &str, bytes: impl Into<Vec<u8>>) -> &mut Self {
        self.objects.insert(
            key.to_string(),
            DemoObject {
                bytes: bytes.into(),
                content_type: content_type.to_string(),
                modified: DEMO_MODIFIED.to_string(),
            },
        );
        self
    }
}

/// In-memory object storage state.
#[derive(Debug)]
struct DemoMinioState {
    buckets: BTreeMap<String, DemoBucket>,
}

impl DemoMinioState {
    fn seeded() -> Self {
        let mut buckets = BTreeMap::new();

        let mut artifacts = DemoBucket::default();
        artifacts
            .insert(
                "README.md",
                "text/plain",
                b"# Kestrel build artifacts\n\nImages, manifests and checksums produced by CI.\n",
            )
            .insert(
                "2026/11/release-notes.txt",
                "text/plain",
                b"Release 2.13.4\n- Fixed retry backoff\n- Updated base image\n",
            )
            .insert(
                "2026/12/manifest.json",
                "application/json",
                pretty_json(json!({
                    "service": "payments-api",
                    "version": "2.14.3",
                    "built_at": "2026-12-14T08:14:31Z",
                    "commit": "4f2c9a1d8e7b6c5a",
                    "images": [
                        {"name": "api", "tag": "2.14.3", "digest": "sha256:9b2f4c1a"},
                        {"name": "worker", "tag": "1.9.0", "digest": "sha256:7d1e8a20"}
                    ],
                    "tests": {"passed": 126, "failed": 0, "ignored": 2}
                })),
            )
            .insert(
                "2026/12/checksums.txt",
                "text/plain",
                b"9b2f4c1a  api-2.14.3.tar.gz\n7d1e8a20  worker-1.9.0.tar.gz\n",
            )
            .insert(
                "2026/12/api-2.14.3.tar.gz",
                "application/gzip",
                vec![
                    0x1f, 0x8b, 0x08, 0x00, 0xff, 0xfe, 0x00, 0x03, 0x2e, 0x00, 0x91,
                ],
            );
        buckets.insert("artifacts".to_string(), artifacts);

        let mut backups = DemoBucket::default();
        backups
            .insert(
                "2026/12/payments-2026-12-14.dump",
                "application/octet-stream",
                vec![0xff, 0xfe, 0x50, 0x47, 0x00, 0x01, 0x80, 0x00, 0x42, 0x41],
            )
            .insert(
                "2026/12/orders-2026-12-14.dump",
                "application/octet-stream",
                vec![0x50, 0x47, 0x00, 0x02, 0xfe, 0xff, 0x10, 0x20, 0x30],
            )
            .insert(
                "logs/backup-run.log",
                "text/plain",
                b"2026-12-14T02:00:01Z INFO starting nightly backup\n2026-12-14T02:03:14Z INFO payments: 4.2 GiB dumped\n2026-12-14T02:05:40Z INFO orders: 1.8 GiB dumped\n2026-12-14T02:05:41Z INFO backup completed successfully\n",
            )
            .insert(
                "logs/retention-policy.json",
                "application/json",
                pretty_json(json!({
                    "keep_daily": 7,
                    "keep_weekly": 4,
                    "keep_monthly": 12,
                    "storage_class": "STANDARD"
                })),
            );
        buckets.insert("backups".to_string(), backups);

        let mut exports = DemoBucket::default();
        exports
            .insert(
                "2026/12/users.csv",
                "text/csv",
                b"id,username,email,status\n1001,ayla1001,ayla1001@example.test,active\n1002,bora1002,bora1002@example.test,active\n1003,ceren1003,ceren1003@example.test,suspended\n",
            )
            .insert(
                "2026/12/orders.json",
                "application/json",
                pretty_json(json!({
                    "exported_at": "2026-12-14T09:45:00Z",
                    "count": 3,
                    "orders": [
                        {"id": "ord_10000", "customer_id": "cus_4400", "total": 149.9, "currency": "TRY"},
                        {"id": "ord_10001", "customer_id": "cus_4401", "total": 172.4, "currency": "TRY"},
                        {"id": "ord_10002", "customer_id": "cus_4402", "total": 194.9, "currency": "TRY"}
                    ]
                })),
            )
            .insert(
                "logs/export-2026-12-14.log",
                "text/plain",
                b"2026-12-14T09:44:52Z INFO export job started\n2026-12-14T09:45:00Z INFO wrote 3 orders to 2026/12/orders.json\n2026-12-14T09:45:01Z INFO export finished\n",
            )
            .insert(
                "schema.json",
                "application/json",
                pretty_json(json!({
                    "bucket": "exports",
                    "version": 1,
                    "formats": ["csv", "json"]
                })),
            );
        buckets.insert("exports".to_string(), exports);

        Self { buckets }
    }
}

fn pretty_json(value: Value) -> Vec<u8> {
    serde_json::to_string_pretty(&value)
        .unwrap_or_else(|_| "{}".to_string())
        .into_bytes()
}

/// Lock helper that ignores poisoning.
fn lock_state(state: &Mutex<DemoMinioState>) -> std::sync::MutexGuard<'_, DemoMinioState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn parse_cursor(cursor: Option<&str>) -> CoreResult<usize> {
    let Some(cursor) = cursor.map(str::trim).filter(|cursor| !cursor.is_empty()) else {
        return Ok(0);
    };
    cursor
        .parse::<usize>()
        .map_err(|_| CoreError::Provider(format!("invalid MinIO listing cursor `{cursor}`")))
}

fn unknown_bucket(bucket: &str) -> CoreError {
    CoreError::Provider(format!("MinIO bucket `{bucket}` was not found"))
}

/// Lists one delimiter-separated page of a bucket.
fn list_bucket(
    bucket: &DemoBucket,
    prefix: &str,
    cursor: Option<&str>,
    limit: usize,
) -> CoreResult<(Vec<ObjectEntry>, Option<String>)> {
    let start = parse_cursor(cursor)?;
    let limit = limit.max(1);

    let mut common_prefixes = BTreeSet::new();
    let mut objects = Vec::new();
    for (key, object) in &bucket.objects {
        if !key.starts_with(prefix) {
            continue;
        }
        let remainder = &key[prefix.len()..];
        if let Some(index) = remainder.find('/') {
            common_prefixes.insert(format!("{prefix}{}", &remainder[..=index]));
        } else if !remainder.is_empty() {
            objects.push(ObjectEntry {
                key: key.clone(),
                size: object.bytes.len() as u64,
                modified: Some(object.modified.clone()),
                is_prefix: false,
            });
        }
    }

    let mut entries: Vec<ObjectEntry> = common_prefixes
        .into_iter()
        .map(|key| ObjectEntry {
            key,
            size: 0,
            modified: None,
            is_prefix: true,
        })
        .collect();
    entries.extend(objects);
    entries.sort_by(|left, right| left.key.cmp(&right.key));

    if start >= entries.len() {
        return Ok((Vec::new(), None));
    }
    let end = (start + limit).min(entries.len());
    let page = entries[start..end].to_vec();
    let next = (end < entries.len()).then(|| end.to_string());
    Ok((page, next))
}

/// Demo MinIO connection.
struct DemoMinioConnection {
    id: Uuid,
    read_only: bool,
    state: Arc<Mutex<DemoMinioState>>,
}

impl DemoMinioConnection {
    fn unknown_bucket(bucket: &str) -> CoreError {
        unknown_bucket(bucket)
    }
}

#[async_trait]
impl ConnectionProvider for DemoMinioConnection {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Minio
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

    fn as_object(self: Arc<Self>) -> Option<Arc<dyn ObjectStorageProvider>> {
        Some(self)
    }

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }
}

#[async_trait]
impl ObjectStorageProvider for DemoMinioConnection {
    async fn list_buckets(&self) -> CoreResult<Vec<String>> {
        Ok(lock_state(&self.state).buckets.keys().cloned().collect())
    }

    async fn list_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> CoreResult<(Vec<ObjectEntry>, Option<String>)> {
        let state = lock_state(&self.state);
        let bucket = state
            .buckets
            .get(bucket)
            .ok_or_else(|| Self::unknown_bucket(bucket))?;
        list_bucket(bucket, prefix.unwrap_or(""), cursor, limit)
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        max_bytes: Option<u64>,
    ) -> CoreResult<ObjectData> {
        let state = lock_state(&self.state);
        let stored_bucket = state
            .buckets
            .get(bucket)
            .ok_or_else(|| Self::unknown_bucket(bucket))?;
        let object = stored_bucket.objects.get(key).ok_or_else(|| {
            CoreError::Provider(format!(
                "MinIO object `{key}` was not found in bucket `{bucket}`"
            ))
        })?;

        let total = object.bytes.len() as u64;
        let (bytes, truncated) = match max_bytes {
            Some(cap) if cap < total => {
                let take = usize::try_from(cap).unwrap_or(usize::MAX);
                (object.bytes[..take].to_vec(), true)
            }
            _ => (object.bytes.clone(), false),
        };
        Ok(ObjectData {
            bytes,
            content_type: Some(object.content_type.clone()),
            size: total,
            truncated,
        })
    }

    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> CoreResult<()> {
        ensure_writable(self.read_only)?;
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(CoreError::Unsupported(
                "uploads larger than 64 MiB are not supported",
            ));
        }

        let mut state = lock_state(&self.state);
        let bucket = state
            .buckets
            .get_mut(bucket)
            .ok_or_else(|| Self::unknown_bucket(bucket))?;
        bucket.objects.insert(
            key.to_string(),
            DemoObject {
                bytes,
                content_type: content_type
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or("application/octet-stream")
                    .to_string(),
                modified: DEMO_MODIFIED.to_string(),
            },
        );
        Ok(())
    }

    async fn delete_object(&self, bucket: &str, key: &str) -> CoreResult<()> {
        ensure_writable(self.read_only)?;
        let mut state = lock_state(&self.state);
        let bucket = state
            .buckets
            .get_mut(bucket)
            .ok_or_else(|| Self::unknown_bucket(bucket))?;
        bucket.objects.remove(key);
        Ok(())
    }
}

#[async_trait]
impl ResourceProvider for DemoMinioConnection {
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
        if kind != &ResourceKind::Other(BUCKET_LABEL.to_string()) {
            return Ok(Vec::new());
        }

        let state = lock_state(&self.state);
        Ok(state
            .buckets
            .iter()
            .map(|(name, bucket)| ResourceSummary {
                reference: ResourceRef {
                    kind: ResourceKind::Other(BUCKET_LABEL.to_string()),
                    namespace: None,
                    name: name.clone(),
                },
                status: None,
                level: StatusLevel::Ok,
                detail: Some(format!("{} objects", bucket.objects.len())),
                age: None,
                containers: Vec::new(),
            })
            .collect())
    }

    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
        if reference.kind != ResourceKind::Other(BUCKET_LABEL.to_string()) {
            return Err(CoreError::Unsupported(
                "MinIO only exposes bucket resources for inspection",
            ));
        }
        let state = lock_state(&self.state);
        let bucket = state
            .buckets
            .get(&reference.name)
            .ok_or_else(|| Self::unknown_bucket(&reference.name))?;
        let objects = bucket.objects.len();
        let yaml = serde_json::to_string_pretty(&json!({
            "bucket": reference.name,
            "objects": objects,
            "path_style": true,
        }))?;
        Ok(ResourceDetail {
            yaml,
            describe: format!(
                "bucket: {}\nobjects: {objects}\npath style: enabled",
                reference.name
            ),
        })
    }
}

/// Factory for the in-process demo MinIO server.
pub struct DemoMinioFactory;

#[async_trait]
impl ProviderFactory for DemoMinioFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Minio
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoMinioConnection {
            id: profile.id,
            read_only: profile.read_only,
            state: Arc::new(Mutex::new(DemoMinioState::seeded())),
        }))
    }
}

/// The MinIO profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "storage-dev",
        ServiceKind::Minio,
        Environment::Dev,
        "minio.dev.internal",
        AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "kestrel".to_string(),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some("artifacts".to_string());
    profile.read_only = false;
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{InMemorySecretStore, ProviderFactory};

    async fn connect(read_only: bool) -> Arc<dyn ConnectionProvider> {
        let mut profile = profile();
        profile.read_only = read_only;
        DemoMinioFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("demo connect")
    }

    #[test]
    fn storage_dev_profile_is_writable() {
        let profile = profile();
        assert_eq!(profile.name, "storage-dev");
        assert_eq!(profile.environment, Environment::Dev);
        assert!(!profile.read_only);
        assert!(profile.validate().is_ok());
    }

    #[tokio::test]
    async fn seeded_buckets_have_nested_prefixes_and_previewable_objects() {
        let provider = connect(false).await;
        let objects = provider.clone().as_object().expect("objects");
        assert_eq!(
            objects.list_buckets().await.unwrap(),
            vec!["artifacts", "backups", "exports"]
        );

        let (root, cursor) = objects
            .list_objects("artifacts", None, None, 100)
            .await
            .unwrap();
        assert!(cursor.is_none());
        assert!(
            root.iter()
                .any(|entry| entry.is_prefix && entry.key == "2026/")
        );
        assert!(
            root.iter()
                .any(|entry| !entry.is_prefix && entry.key == "README.md")
        );

        let (months, _) = objects
            .list_objects("artifacts", Some("2026/"), None, 100)
            .await
            .unwrap();
        assert!(
            months
                .iter()
                .any(|entry| entry.is_prefix && entry.key == "2026/12/")
        );

        let (december, _) = objects
            .list_objects("artifacts", Some("2026/12/"), None, 100)
            .await
            .unwrap();
        assert!(
            december
                .iter()
                .any(|entry| entry.key == "2026/12/manifest.json")
        );
        assert!(
            december
                .iter()
                .any(|entry| entry.key == "2026/12/api-2.14.3.tar.gz")
        );

        let (backup_logs, _) = objects
            .list_objects("backups", Some("logs/"), None, 100)
            .await
            .unwrap();
        assert!(
            backup_logs
                .iter()
                .any(|entry| entry.key == "logs/backup-run.log")
        );

        let manifest = objects
            .get_object("artifacts", "2026/12/manifest.json", None)
            .await
            .unwrap();
        assert_eq!(manifest.content_type.as_deref(), Some("application/json"));
        let parsed: Value = serde_json::from_slice(&manifest.bytes).unwrap();
        assert_eq!(parsed["service"], "payments-api");

        let binary = objects
            .get_object("artifacts", "2026/12/api-2.14.3.tar.gz", None)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&binary.bytes).is_err());
    }

    #[tokio::test]
    async fn listings_paginate_and_truncate_previews() {
        let provider = connect(false).await;
        let objects = provider.clone().as_object().expect("objects");
        let (first, cursor) = objects
            .list_objects("exports", Some("2026/12/"), None, 1)
            .await
            .unwrap();
        assert_eq!(first.len(), 1);
        let cursor = cursor.expect("more objects");
        let (second, cursor) = objects
            .list_objects("exports", Some("2026/12/"), Some(&cursor), 10)
            .await
            .unwrap();
        assert!(!second.is_empty());
        assert!(cursor.is_none());

        let data = objects
            .get_object("exports", "2026/12/orders.json", Some(12))
            .await
            .unwrap();
        assert!(data.truncated);
        assert_eq!(data.bytes.len(), 12);
        assert!(data.size > 12);
    }

    #[tokio::test]
    async fn uploads_and_deletes_mutate_but_read_only_is_enforced() {
        let provider = connect(false).await;
        let objects = provider.clone().as_object().expect("objects");
        objects
            .put_object(
                "exports",
                "2026/12/upload.json",
                b"{\"ok\":true}".to_vec(),
                Some("application/json"),
            )
            .await
            .unwrap();
        let stored = objects
            .get_object("exports", "2026/12/upload.json", None)
            .await
            .unwrap();
        assert_eq!(stored.bytes, b"{\"ok\":true}");
        assert_eq!(stored.content_type.as_deref(), Some("application/json"));

        objects
            .delete_object("exports", "2026/12/upload.json")
            .await
            .unwrap();
        assert!(
            objects
                .get_object("exports", "2026/12/upload.json", None)
                .await
                .is_err()
        );

        let read_only = connect(true).await;
        let read_only_objects = read_only.clone().as_object().expect("objects");
        let err = read_only_objects
            .put_object("exports", "x.txt", b"x".to_vec(), None)
            .await
            .expect_err("read-only upload must fail");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
        let err = read_only_objects
            .delete_object("exports", "schema.json")
            .await
            .expect_err("read-only delete must fail");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn resource_browser_lists_buckets() {
        let provider = connect(false).await;
        let resources = provider.clone().as_resources().expect("resources");
        assert_eq!(
            resources.root_kinds(),
            &[ResourceKind::Other("Bucket".to_string())]
        );
        let buckets = resources
            .list(&ResourceKind::Other("Bucket".to_string()), None)
            .await
            .unwrap();
        assert_eq!(buckets.len(), 3);
        let detail = resources.inspect(&buckets[0].reference).await.unwrap();
        assert!(detail.yaml.contains("\"bucket\": \"artifacts\""));
        assert!(detail.describe.contains("path style: enabled"));
    }
}
