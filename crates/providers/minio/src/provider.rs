//! MinIO connection, object storage and thin resource browsing.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use kestrel_core::{
    ConnectionProvider, CoreError, CoreResult, ObjectData, ObjectEntry, ObjectStorageProvider,
    ResourceDetail, ResourceKind, ResourceProvider, ResourceRef, ResourceSummary, ServiceKind,
    StatusLevel, ensure_writable,
};
use kestrel_provider_http::map_reqwest_error;
use s3::Bucket;
use s3::creds::Credentials;
use s3::error::S3Error;
use s3::region::Region;
use uuid::Uuid;

use crate::config::MinioConfig;

/// Maximum object size accepted by [`MinioProvider::put_object`].
///
/// Uploads are buffered in memory before they are signed, so the cap keeps a single accidental
/// multi-gigabyte upload from exhausting the UI process. Larger objects must be uploaded with a
/// dedicated tool.
pub const MAX_UPLOAD_BYTES: usize = 64 * 1024 * 1024;

/// Label of the single [`ResourceKind`] exposed by the thin resource browser.
const BUCKET_LABEL: &str = "Bucket";

/// Delimiter used to turn key segments into virtual folders.
const DELIMITER: &str = "/";

static ROOT_KINDS: LazyLock<Vec<ResourceKind>> =
    LazyLock::new(|| vec![ResourceKind::Other(BUCKET_LABEL.to_string())]);

/// MinIO / S3 compatible object storage provider.
pub struct MinioProvider {
    id: Uuid,
    read_only: bool,
    endpoint: String,
    region_name: String,
    credentials: Credentials,
}

impl MinioProvider {
    /// Creates a provider for already resolved settings.
    ///
    /// No network I/O happens here; credentials are validated and the endpoint is normalized.
    pub fn new(id: Uuid, read_only: bool, config: MinioConfig) -> CoreResult<Self> {
        let endpoint = crate::config::normalize_endpoint(config.endpoint())?;
        let credentials = Credentials::new(
            Some(config.access_key()),
            Some(config.secret_key()),
            None,
            None,
            None,
        )
        .map_err(|err| CoreError::Auth(format!("invalid MinIO credentials: {err}")))?;

        Ok(Self {
            id,
            read_only,
            endpoint,
            region_name: config.region().to_string(),
            credentials,
        })
    }

    /// Normalized endpoint (`http://host:9000`), without a trailing slash.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Region name used for request signing.
    pub fn region_name(&self) -> &str {
        &self.region_name
    }

    /// Region descriptor shared by every bucket handle.
    fn region(&self) -> Region {
        Region::Custom {
            region: self.region_name.clone(),
            endpoint: self.endpoint.clone(),
        }
    }

    /// Builds a path-style bucket handle, reusing the provider credentials.
    fn bucket(&self, name: &str) -> CoreResult<Box<Bucket>> {
        let bucket =
            Bucket::new(name, self.region(), self.credentials.clone()).map_err(map_s3_error)?;
        Ok(bucket.with_path_style())
    }
}

#[async_trait]
impl ConnectionProvider for MinioProvider {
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
        ObjectStorageProvider::list_buckets(self).await.map(|_| ())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        // `rust-s3` owns its HTTP client per bucket handle; nothing is kept open between calls.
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
impl ObjectStorageProvider for MinioProvider {
    async fn list_buckets(&self) -> CoreResult<Vec<String>> {
        let response = Bucket::list_buckets(self.region(), self.credentials.clone())
            .await
            .map_err(map_s3_error)?;
        Ok(response.bucket_names().collect())
    }

    async fn list_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> CoreResult<(Vec<ObjectEntry>, Option<String>)> {
        let handle = self.bucket(bucket)?;
        let (page, _status) = handle
            .list_page(
                prefix.unwrap_or_default().to_string(),
                Some(DELIMITER.to_string()),
                cursor.map(str::to_string),
                None,
                Some(limit.max(1)),
            )
            .await
            .map_err(map_s3_error)?;

        let mut entries: Vec<ObjectEntry> = page
            .contents
            .into_iter()
            .map(|object| ObjectEntry {
                key: object.key,
                size: object.size,
                modified: Some(object.last_modified),
                is_prefix: false,
            })
            .collect();

        for common in page.common_prefixes.unwrap_or_default() {
            entries.push(ObjectEntry {
                key: common.prefix,
                size: 0,
                modified: None,
                is_prefix: true,
            });
        }
        entries.sort_by(|left, right| left.key.cmp(&right.key));

        let next = if page.is_truncated {
            page.next_continuation_token
                .filter(|token| !token.is_empty())
        } else {
            None
        };
        Ok((entries, next))
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        max_bytes: Option<u64>,
    ) -> CoreResult<ObjectData> {
        let handle = self.bucket(bucket)?;

        match max_bytes {
            None => {
                let response = handle.get_object(key).await.map_err(map_s3_error)?;
                let headers = response.headers();
                let content_type = header(&headers, "content-type");
                let size = header_u64(&headers, "content-length")
                    .unwrap_or_else(|| response.as_slice().len() as u64);
                Ok(ObjectData {
                    bytes: response.to_vec(),
                    content_type,
                    size,
                    truncated: false,
                })
            }
            Some(cap) => {
                // `get_object_range` is inclusive: reading `cap - 1` returns at most `cap` bytes.
                let response = match handle
                    .get_object_range(key, 0, Some(cap.saturating_sub(1)))
                    .await
                {
                    Ok(response) => response,
                    // S3-compatible servers answer a range request for a 0-byte object with 416.
                    Err(err) if is_range_not_satisfiable(&err) => {
                        return Ok(empty_object_data(None));
                    }
                    Err(err) => return Err(map_s3_error(err)),
                };
                let headers = response.headers();
                let content_type = header(&headers, "content-type");
                let total = header(&headers, "content-range")
                    .and_then(|value| content_range_total(&value))
                    .unwrap_or_else(|| response.as_slice().len() as u64);
                if total == 0 {
                    return Ok(empty_object_data(content_type));
                }

                let mut bytes = response.to_vec();
                bytes.truncate(usize::try_from(cap).unwrap_or(usize::MAX));

                Ok(ObjectData {
                    bytes,
                    content_type,
                    size: total,
                    truncated: total > cap,
                })
            }
        }
    }

    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        bytes: Vec<u8>,
        content_type: Option<&str>,
    ) -> CoreResult<()> {
        // Enforce the read-only policy before any network or credential work.
        ensure_writable(self.read_only)?;

        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(CoreError::Unsupported(
                "uploads larger than 64 MiB are not supported",
            ));
        }

        tracing::debug!(bucket, key, size = bytes.len(), "uploading MinIO object");
        let handle = self.bucket(bucket)?;
        handle
            .put_object_with_content_type(
                key,
                &bytes,
                content_type.unwrap_or("application/octet-stream"),
            )
            .await
            .map_err(map_s3_error)?;
        Ok(())
    }

    async fn delete_object(&self, bucket: &str, key: &str) -> CoreResult<()> {
        // Enforce the read-only policy before any network or credential work.
        ensure_writable(self.read_only)?;

        tracing::debug!(bucket, key, "deleting MinIO object");
        let handle = self.bucket(bucket)?;
        handle.delete_object(key).await.map_err(map_s3_error)?;
        Ok(())
    }
}

#[async_trait]
impl ResourceProvider for MinioProvider {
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

        let buckets = ObjectStorageProvider::list_buckets(self).await?;
        Ok(buckets
            .into_iter()
            .map(|bucket| ResourceSummary {
                reference: ResourceRef {
                    kind: ResourceKind::Other(BUCKET_LABEL.to_string()),
                    namespace: None,
                    name: bucket,
                },
                status: None,
                level: StatusLevel::Ok,
                detail: None,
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

        let (entries, cursor) =
            ObjectStorageProvider::list_objects(self, &reference.name, None, None, 1).await?;
        let objects = if entries.is_empty() && cursor.is_none() {
            "empty"
        } else {
            "present"
        };

        Ok(ResourceDetail {
            yaml: format!("bucket: {}\nobjects: {objects}\n", reference.name),
            describe: format!(
                "bucket: {}\nobjects: {objects}\npath style: enabled",
                reference.name
            ),
        })
    }
}

/// Reads a response header written in lowercase by `reqwest`.
fn header(headers: &std::collections::HashMap<String, String>, name: &str) -> Option<String> {
    headers
        .get(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Reads a numeric response header.
fn header_u64(headers: &std::collections::HashMap<String, String>, name: &str) -> Option<u64> {
    header(headers, name).and_then(|value| value.parse().ok())
}

/// Empty download result used for 0-byte objects and unsatisfiable range responses.
fn empty_object_data(content_type: Option<String>) -> ObjectData {
    ObjectData {
        bytes: Vec::new(),
        content_type,
        size: 0,
        truncated: false,
    }
}

/// Whether `err` is an HTTP 416 range-not-satisfiable response.
fn is_range_not_satisfiable(err: &S3Error) -> bool {
    matches!(err, S3Error::HttpFailWithBody(416, _))
}

/// Extracts the total object size from a `Content-Range: bytes 0-1023/123456` header.
///
/// Returns `None` for `*` totals and malformed values so callers can fall back to the number of
/// bytes they actually received.
fn content_range_total(value: &str) -> Option<u64> {
    value.rsplit_once('/')?.1.trim().parse().ok()
}

/// Maps a `rust-s3` failure to the provider-neutral error type without leaking credentials.
fn map_s3_error(err: S3Error) -> CoreError {
    match err {
        S3Error::HttpFailWithBody(status, body) => {
            let message = format_s3_http_error(status, &body);
            if status == 401 || status == 403 {
                CoreError::Auth(message)
            } else {
                CoreError::Provider(message)
            }
        }
        S3Error::Credentials(err) => CoreError::Auth(format!("invalid MinIO credentials: {err}")),
        S3Error::Reqwest(err) => map_reqwest_error(err),
        other => CoreError::Provider(other.to_string()),
    }
}

/// Formats an S3 HTTP error response, preferring structured `<Code>`/`<Message>` fields over a
/// raw XML dump.
fn format_s3_http_error(status: u16, body: &str) -> String {
    let code = xml_tag_text(body, "Code").map(|value| collapse_whitespace(&value));
    let detail = xml_tag_text(body, "Message").map(|value| collapse_whitespace(&value));

    if code.is_some() || detail.is_some() {
        let message = match (code, detail) {
            (Some(code), Some(detail)) => format!("HTTP {status} ({code}): {detail}"),
            (Some(code), None) => format!("HTTP {status} ({code})"),
            (None, Some(detail)) => format!("HTTP {status}: {detail}"),
            (None, None) => format!("HTTP {status}"),
        };
        return truncate(&message);
    }

    let snippet = collapse_whitespace(body);
    if snippet.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {}", truncate(&snippet))
    }
}

/// Extracts the text content of the first non-empty `<tag>...</tag>` element in `xml`.
fn xml_tag_text(xml: &str, tag: &str) -> Option<String> {
    let open_prefix = format!("<{tag}");
    let close_tag = format!("</{tag}>");
    let mut search_from = 0;

    while let Some(relative_start) = xml[search_from..].find(&open_prefix) {
        let start = search_from + relative_start;
        let after_name = &xml[start + open_prefix.len()..];
        let boundary = after_name.chars().next()?;
        if boundary != '>' && !boundary.is_whitespace() {
            // A longer tag name such as `<StatusCode>` must not match `<Code>`.
            search_from = start + open_prefix.len();
            continue;
        }
        let open_end = after_name.find('>')?;
        let content_start = start + open_prefix.len() + open_end + 1;
        let relative_end = xml[content_start..].find(&close_tag)?;
        let raw = xml[content_start..content_start + relative_end].trim();
        if raw.is_empty() {
            return None;
        }
        return Some(decode_xml_entities(raw));
    }
    None
}

/// Decodes the handful of XML entities that appear in S3 error codes and messages.
fn decode_xml_entities(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Collapses a multi-line value to a single space-separated line.
fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Collapses an error body and keeps it short enough for logs.
fn truncate(value: &str) -> String {
    const MAX_CHARS: usize = 240;
    if value.chars().count() <= MAX_CHARS {
        return value.to_string();
    }
    let mut snippet: String = value.chars().take(MAX_CHARS - 1).collect();
    snippet.push('…');
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline(read_only: bool) -> MinioProvider {
        MinioProvider::new(
            Uuid::new_v4(),
            read_only,
            MinioConfig::new("http://127.0.0.1:1", "us-east-1", "key", "secret"),
        )
        .expect("offline provider")
    }

    #[test]
    fn metadata_is_exposed_without_connecting() {
        let provider = offline(true);
        assert_eq!(provider.kind(), ServiceKind::Minio);
        assert!(provider.read_only());
        assert_ne!(provider.id(), Uuid::nil());
        assert_eq!(provider.endpoint(), "http://127.0.0.1:1");
        assert_eq!(provider.region_name(), "us-east-1");
    }

    #[test]
    fn capabilities_are_advertised() {
        let provider = Arc::new(offline(false));
        assert!(provider.clone().as_object().is_some());
        assert!(provider.clone().as_resources().is_some());
        assert!(provider.clone().as_sql().is_none());
        assert!(provider.clone().as_kv().is_none());
        assert!(provider.clone().as_logs().is_none());
        assert!(provider.clone().as_queue().is_none());
        assert!(provider.as_cicd().is_none());
    }

    #[test]
    fn resource_root_is_the_bucket_kind() {
        let provider = offline(true);
        assert_eq!(
            ResourceProvider::root_kinds(&provider),
            &[ResourceKind::Other("Bucket".to_string())]
        );
        assert!(ResourceProvider::child_kinds(&provider, &ResourceKind::Namespace).is_empty());
    }

    #[tokio::test]
    async fn disconnect_is_a_noop() {
        offline(true).disconnect().await.expect("disconnect");
    }

    #[tokio::test]
    async fn upload_is_rejected_before_networking() {
        let provider = offline(true);
        let err = provider
            .put_object("assets", "logo.txt", b"hello".to_vec(), None)
            .await
            .expect_err("read-only connections must reject uploads");

        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
        assert_eq!(
            err.to_string(),
            "operation blocked: Connection is read-only"
        );
    }

    #[tokio::test]
    async fn delete_is_rejected_before_networking() {
        let provider = offline(true);
        let err = provider
            .delete_object("assets", "logo.txt")
            .await
            .expect_err("read-only connections must reject deletes");

        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn oversize_upload_is_rejected_without_networking() {
        let provider = offline(false);
        let bytes = vec![0u8; MAX_UPLOAD_BYTES + 1];
        let err = provider
            .put_object("assets", "huge.bin", bytes, None)
            .await
            .expect_err("uploads are capped at 64 MiB");

        assert!(matches!(err, CoreError::Unsupported(_)));
        assert!(err.to_string().contains("64 MiB"));
    }

    #[tokio::test]
    async fn read_only_wins_over_the_upload_cap() {
        let provider = offline(true);
        let bytes = vec![0u8; MAX_UPLOAD_BYTES + 1];
        let err = provider
            .put_object("assets", "huge.bin", bytes, None)
            .await
            .expect_err("read-only connections are rejected first");

        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[test]
    fn range_not_satisfiable_and_empty_objects_are_handled() {
        assert!(is_range_not_satisfiable(&S3Error::HttpFailWithBody(
            416,
            String::new()
        )));
        assert!(!is_range_not_satisfiable(&S3Error::HttpFailWithBody(
            404,
            String::new()
        )));

        let empty = empty_object_data(Some("text/plain".to_string()));
        assert_eq!(
            empty,
            ObjectData {
                bytes: Vec::new(),
                content_type: Some("text/plain".to_string()),
                size: 0,
                truncated: false,
            }
        );
    }

    #[test]
    fn content_range_total_parses_s3_ranges() {
        assert_eq!(content_range_total("bytes 0-1023/123456"), Some(123_456));
        assert_eq!(content_range_total("bytes 0-0/1"), Some(1));
        assert_eq!(content_range_total("bytes 10-19/20"), Some(20));
        assert_eq!(content_range_total("bytes */1234"), Some(1234));
        assert_eq!(content_range_total("bytes 0-1023/*"), None);
        assert_eq!(content_range_total("garbage"), None);
        assert_eq!(content_range_total(""), None);
    }

    #[test]
    fn error_bodies_are_truncated() {
        let body = "x".repeat(1_000);
        let err = map_s3_error(S3Error::HttpFailWithBody(500, body));
        let message = err.to_string();
        assert!(message.contains("HTTP 500"));
        assert!(message.ends_with('…'));
    }

    #[test]
    fn auth_failures_map_to_auth_errors() {
        let err = map_s3_error(S3Error::HttpFailWithBody(403, "AccessDenied".to_string()));
        assert!(matches!(err, CoreError::Auth(_)));

        let err = map_s3_error(S3Error::HttpFailWithBody(401, String::new()));
        assert!(matches!(err, CoreError::Auth(_)));
    }

    #[test]
    fn s3_xml_error_bodies_format_code_and_message() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<Error>
  <Code>SignatureDoesNotMatch</Code>
  <Message>The request signature we calculated does not match the signature you provided.</Message>
  <Key>bucket/key</Key>
</Error>"#;
        let err = map_s3_error(S3Error::HttpFailWithBody(403, body.to_string()));
        let CoreError::Auth(message) = err else {
            panic!("expected an auth error");
        };
        assert_eq!(
            message,
            "HTTP 403 (SignatureDoesNotMatch): The request signature we calculated does not match the signature you provided."
        );
        assert!(!message.contains("<Code>"));

        let no_message = "<Error><Code>AccessDenied</Code><Message></Message></Error>";
        let err = map_s3_error(S3Error::HttpFailWithBody(403, no_message.to_string()));
        assert!(matches!(
            err,
            CoreError::Auth(message) if message == "HTTP 403 (AccessDenied)"
        ));

        let not_found =
            "<Error><Code>NoSuchKey</Code><Message>missing &amp; gone</Message></Error>";
        let err = map_s3_error(S3Error::HttpFailWithBody(404, not_found.to_string()));
        assert!(matches!(
            err,
            CoreError::Provider(message)
                if message == "HTTP 404 (NoSuchKey): missing & gone"
        ));
    }

    #[test]
    fn non_xml_error_bodies_fall_back_to_a_snippet() {
        let err = map_s3_error(S3Error::HttpFailWithBody(
            500,
            "<html>\n  <body>proxy error</body>\n</html>".to_string(),
        ));
        let CoreError::Provider(message) = err else {
            panic!("expected a provider error");
        };
        assert_eq!(message, "HTTP 500: <html> <body>proxy error</body> </html>");
    }

    #[test]
    fn provider_normalizes_a_default_https_port() {
        let provider = MinioProvider::new(
            Uuid::new_v4(),
            true,
            MinioConfig::new(
                "https://s3api.example.com:443",
                "us-east-1",
                "key",
                "secret",
            ),
        )
        .expect("provider");
        assert_eq!(provider.endpoint(), "https://s3api.example.com");
    }
}
