//! Live RabbitMQ management API connection, queue browsing and publishing.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use kestrel_core::{
    ConnectionProvider, CoreError, CoreResult, ExchangeInfo, PeekedMessage, PublishOutcome,
    PublishRequest, QueueDetails, QueueInfo, QueueProvider, ResourceDetail, ResourceKind,
    ResourceProvider, ResourceRef, ResourceSummary, ServiceKind, StatusLevel, ensure_writable,
};
use kestrel_provider_http::reqwest::{self, Method, header::HOST};
use kestrel_provider_http::{HttpTarget, build_client, map_reqwest_error, map_status_error};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::{
    BindingRecord, ExchangeRecord, MessageRecord, PublishResponse, QueueDetailsRecord, QueueRecord,
    VHostRecord,
};
use crate::path;

/// Label of the single [`ResourceKind`] exposed by the thin resource browser.
const VHOST_LABEL: &str = "VHost";

/// Upper bound for a single peek request accepted by the RabbitMQ management API.
const PEEK_LIMIT: usize = 100;

/// Broker-side truncation applied to peeked payloads.
const PEEK_TRUNCATE: usize = 50_000;

static ROOT_KINDS: LazyLock<Vec<ResourceKind>> =
    LazyLock::new(|| vec![ResourceKind::Other(VHOST_LABEL.to_string())]);

/// RabbitMQ management API provider.
pub struct RabbitMqProvider {
    id: Uuid,
    read_only: bool,
    target: HttpTarget,
    client: reqwest::Client,
}

impl RabbitMqProvider {
    /// Creates a provider for an already resolved management API target.
    pub fn new(id: Uuid, read_only: bool, target: HttpTarget) -> CoreResult<Self> {
        Ok(Self {
            id,
            read_only,
            target,
            client: build_client()?,
        })
    }

    /// Base URL of the management API, without credentials.
    pub fn base_url(&self) -> &str {
        &self.target.base_url
    }

    /// Performs one authenticated request and deserializes the JSON response.
    async fn send<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> CoreResult<T> {
        let url = format!("{}{path}", self.target.base_url);
        let mut request = self
            .client
            .request(method, url)
            .header(HOST, &self.target.host_header);
        if let Some(auth) = &self.target.auth {
            request = auth.apply(request);
        }
        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request.send().await.map_err(map_reqwest_error)?;
        let status = response.status();
        let text = response.text().await.map_err(map_reqwest_error)?;
        if !status.is_success() {
            return Err(map_status_error(status, &text));
        }

        serde_json::from_str(&text).map_err(|err| {
            CoreError::Provider(format!(
                "invalid JSON from the RabbitMQ management API: {err}"
            ))
        })
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> CoreResult<T> {
        self.send(Method::GET, path, None).await
    }

    async fn post_json<T: DeserializeOwned>(&self, path: &str, body: &Value) -> CoreResult<T> {
        self.send(Method::POST, path, Some(body)).await
    }
}

#[async_trait]
impl ConnectionProvider for RabbitMqProvider {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::RabbitMq
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        let _: Value = self.get_json(path::OVERVIEW).await?;
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        // `reqwest::Client` owns its connection pool and closes idle connections when dropped.
        Ok(())
    }

    fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
        Some(self)
    }

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }
}

#[async_trait]
impl QueueProvider for RabbitMqProvider {
    async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
        let records: Vec<VHostRecord> = self.get_json(path::VHOSTS).await?;
        Ok(records.into_iter().map(|record| record.name).collect())
    }

    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
        let records: Vec<QueueRecord> = self.get_json(&path::queues(vhost)).await?;
        Ok(records
            .into_iter()
            .map(|record| record.into_info(vhost))
            .collect())
    }

    async fn list_exchanges(&self, vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
        let records: Vec<ExchangeRecord> = self.get_json(&path::exchanges(vhost)).await?;
        Ok(records
            .into_iter()
            .map(|record| record.into_info(vhost))
            .collect())
    }

    async fn peek_messages(
        &self,
        vhost: &str,
        queue: &str,
        count: usize,
    ) -> CoreResult<Vec<PeekedMessage>> {
        // Peeking is a read: messages are requeued (`ack_requeue_true`), so it stays available on
        // read-only connections.
        let body = json!({
            "count": count.clamp(1, PEEK_LIMIT),
            "ackmode": "ack_requeue_true",
            "encoding": "auto",
            "truncate": PEEK_TRUNCATE,
        });
        let records: Vec<MessageRecord> = self
            .post_json(&path::queue_messages(vhost, queue), &body)
            .await?;
        Ok(records
            .into_iter()
            .map(MessageRecord::into_peeked)
            .collect())
    }

    async fn publish_message(
        &self,
        vhost: &str,
        exchange: &str,
        request: PublishRequest,
    ) -> CoreResult<PublishOutcome> {
        // Enforce the read-only policy before any network I/O (including secret/target work).
        ensure_writable(self.read_only)?;

        let exchange = path::exchange_name(exchange);
        let mut properties = serde_json::Map::new();
        if let Some(content_type) = request.content_type {
            properties.insert("content_type".to_string(), Value::String(content_type));
        }
        if !request.headers.is_empty() {
            let mut headers = serde_json::Map::with_capacity(request.headers.len());
            for (key, value) in request.headers {
                headers.insert(key, Value::String(value));
            }
            properties.insert("headers".to_string(), Value::Object(headers));
        }

        let body = json!({
            "properties": Value::Object(properties),
            "routing_key": request.routing_key,
            "payload": request.payload,
            "payload_encoding": "string",
        });
        let response: PublishResponse = self
            .post_json(&path::publish(vhost, exchange), &body)
            .await?;

        Ok(PublishOutcome {
            routed: response.routed,
        })
    }

    async fn describe_queue(&self, vhost: &str, name: &str) -> CoreResult<QueueDetails> {
        let record: QueueDetailsRecord = self.get_json(&path::queue_details(vhost, name)).await?;
        let bindings: Vec<BindingRecord> =
            self.get_json(&path::queue_bindings(vhost, name)).await?;
        Ok(record.into_details(vhost, name, bindings))
    }
}

#[async_trait]
impl ResourceProvider for RabbitMqProvider {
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
        if kind != &ResourceKind::Other(VHOST_LABEL.to_string()) {
            return Ok(Vec::new());
        }

        let vhosts = QueueProvider::list_vhosts(self).await?;
        Ok(vhosts
            .into_iter()
            .map(|vhost| ResourceSummary {
                reference: ResourceRef {
                    kind: ResourceKind::Other(VHOST_LABEL.to_string()),
                    namespace: None,
                    name: vhost,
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
        if reference.kind != ResourceKind::Other(VHOST_LABEL.to_string()) {
            return Err(CoreError::Unsupported(
                "RabbitMQ only exposes vhost resources for inspection",
            ));
        }

        let value: Value = self.get_json(&path::vhost(&reference.name)).await?;
        let yaml = serde_json::to_string_pretty(&value)?;
        let describe = match value.get("messages").and_then(Value::as_u64) {
            Some(messages) => format!("vhost: {}\nmessages: {messages}", reference.name),
            None => format!("vhost: {}", reference.name),
        };

        Ok(ResourceDetail { yaml, describe })
    }
}

#[cfg(test)]
mod tests {
    use kestrel_core::{
        AuthMethod, ConnectionProfile, Environment, InMemorySecretStore, ProviderFactory,
        ServiceKind,
    };

    use super::*;
    use crate::RabbitMqProviderFactory;

    fn offline(read_only: bool) -> RabbitMqProvider {
        RabbitMqProvider::new(
            Uuid::new_v4(),
            read_only,
            HttpTarget {
                base_url: "http://127.0.0.1:1".to_string(),
                host_header: "127.0.0.1:1".to_string(),
                auth: None,
            },
        )
        .expect("HTTP client")
    }

    fn profile(read_only: bool) -> ConnectionProfile {
        let mut profile = ConnectionProfile::new(
            "rabbit",
            ServiceKind::RabbitMq,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "guest".to_string(),
                secret_key: kestrel_core::SecretKey::for_profile(Uuid::new_v4()),
            },
        );
        profile.port = Some(1);
        profile.read_only = read_only;
        profile
    }

    #[test]
    fn metadata_is_exposed_without_connecting() {
        let provider = offline(true);
        assert_eq!(provider.kind(), ServiceKind::RabbitMq);
        assert!(provider.read_only());
        assert_ne!(provider.id(), Uuid::nil());
        assert_eq!(provider.base_url(), "http://127.0.0.1:1");
    }

    #[test]
    fn capabilities_are_advertised() {
        let provider = Arc::new(offline(false));
        assert!(provider.clone().as_queue().is_some());
        assert!(provider.clone().as_resources().is_some());
        assert!(provider.clone().as_sql().is_none());
        assert!(provider.clone().as_kv().is_none());
        assert!(provider.clone().as_logs().is_none());
        assert!(provider.clone().as_object().is_none());
        assert!(provider.as_cicd().is_none());
    }

    #[test]
    fn resource_root_is_the_vhost_kind() {
        let provider = offline(true);
        assert_eq!(
            ResourceProvider::root_kinds(&provider),
            &[ResourceKind::Other("VHost".to_string())]
        );
        assert!(ResourceProvider::child_kinds(&provider, &ResourceKind::Namespace).is_empty());
    }

    #[tokio::test]
    async fn disconnect_is_a_noop() {
        offline(true).disconnect().await.expect("disconnect");
    }

    #[tokio::test]
    async fn publish_is_rejected_before_networking() {
        let provider = offline(true);
        let err = provider
            .publish_message(
                "/",
                "",
                PublishRequest {
                    routing_key: "jobs".to_string(),
                    payload: "{}".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .expect_err("read-only connections must reject publishes");

        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
        assert_eq!(
            err.to_string(),
            "operation blocked: Connection is read-only"
        );
    }

    #[tokio::test]
    async fn peek_is_allowed_on_read_only_connections() {
        let provider = offline(true);
        let err = provider
            .peek_messages("/", "jobs", 5)
            .await
            .expect_err("nothing listens on port 1");
        assert!(
            !matches!(err, CoreError::ReadOnlyViolation(_)),
            "peeking only requeues messages and must not be blocked: {err:?}"
        );
    }

    #[test]
    fn factory_supports_rabbitmq_credential_profiles() {
        let factory = RabbitMqProviderFactory;
        assert_eq!(factory.kind(), ServiceKind::RabbitMq);
        assert!(factory.supports(&profile(false)));

        let mut redis = profile(false);
        redis.kind = ServiceKind::Redis;
        assert!(!factory.supports(&redis));
    }

    #[tokio::test]
    async fn factory_requires_the_stored_secret_without_networking() {
        let factory = RabbitMqProviderFactory;
        let err = match factory
            .connect(&profile(false), Arc::new(InMemorySecretStore::new()))
            .await
        {
            Ok(_) => panic!("missing secret must be reported at connect time"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::SecretNotFound(_)));
    }
}
