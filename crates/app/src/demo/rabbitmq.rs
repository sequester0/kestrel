//! Demo RabbitMQ brokers, queues, exchanges and peekable messages.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex};

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, Environment,
    ExchangeInfo, PeekedMessage, ProviderFactory, PublishOutcome, PublishRequest, QueueInfo,
    QueueProvider, ResourceDetail, ResourceKind, ResourceProvider, ResourceRef, ResourceSummary,
    SecretKey, SecretStore, ServiceKind, StatusLevel, ensure_writable,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Label of the thin resource browser kind.
const VHOST_LABEL: &str = "VHost";

/// Maximum number of messages returned by one peek.
const PEEK_LIMIT: usize = 100;

static ROOT_KINDS: LazyLock<Vec<ResourceKind>> =
    LazyLock::new(|| vec![ResourceKind::Other(VHOST_LABEL.to_string())]);

/// One queue with its broker stats and peekable messages.
#[derive(Debug, Clone)]
struct DemoQueue {
    info: QueueInfo,
    messages: Vec<PeekedMessage>,
}

/// In-memory broker state.
#[derive(Debug)]
struct DemoRabbitState {
    vhosts: Vec<String>,
    exchanges: BTreeMap<String, Vec<ExchangeInfo>>,
    queues: BTreeMap<String, BTreeMap<String, DemoQueue>>,
    publish_counter: u64,
}

impl DemoRabbitState {
    fn seeded() -> Self {
        let vhosts = vec!["/".to_string(), "/payments".to_string()];
        let exchanges = seed_exchanges();
        let queues = seed_queues();
        Self {
            vhosts,
            exchanges,
            queues,
            publish_counter: 0,
        }
    }
}

fn seed_exchanges() -> BTreeMap<String, Vec<ExchangeInfo>> {
    let mut exchanges = BTreeMap::new();
    exchanges.insert(
        "/".to_string(),
        vec![
            exchange("/", "amq.default", "direct", true, false),
            exchange("/", "amq.direct", "direct", true, false),
            exchange("/", "amq.fanout", "fanout", true, false),
            exchange("/", "amq.topic", "topic", true, false),
            exchange("/", "orders.events", "topic", true, false),
            exchange("/", "notifications.fanout", "fanout", true, false),
        ],
    );
    exchanges.insert(
        "/payments".to_string(),
        vec![
            exchange("/payments", "amq.default", "direct", true, false),
            exchange("/payments", "amq.direct", "direct", true, false),
            exchange("/payments", "amq.topic", "topic", true, false),
            exchange("/payments", "payments.events", "topic", true, false),
            exchange("/payments", "payments.retry", "direct", true, false),
            exchange("/payments", "dlx.payments", "fanout", true, true),
        ],
    );
    exchanges
}

fn exchange(vhost: &str, name: &str, kind: &str, durable: bool, internal: bool) -> ExchangeInfo {
    ExchangeInfo {
        name: name.to_string(),
        vhost: vhost.to_string(),
        kind: kind.to_string(),
        durable,
        internal,
    }
}

fn seed_queues() -> BTreeMap<String, BTreeMap<String, DemoQueue>> {
    let mut queues = BTreeMap::new();
    queues.insert(
        "/".to_string(),
        BTreeMap::from([
            (
                "orders.created".to_string(),
                seeded_queue(
                    "/",
                    "orders.created",
                    "running",
                    true,
                    128,
                    3,
                    4,
                    Some(12.5),
                    Some(11.8),
                ),
            ),
            (
                "payments.retry".to_string(),
                seeded_queue(
                    "/",
                    "payments.retry",
                    "running",
                    true,
                    34,
                    2,
                    1,
                    Some(2.4),
                    Some(2.1),
                ),
            ),
            (
                "emails.outbound".to_string(),
                seeded_queue(
                    "/",
                    "emails.outbound",
                    "running",
                    true,
                    17,
                    1,
                    2,
                    Some(4.7),
                    Some(4.5),
                ),
            ),
            (
                "dead-letter".to_string(),
                seeded_queue(
                    "/",
                    "dead-letter",
                    "idle",
                    true,
                    6,
                    0,
                    0,
                    Some(0.0),
                    Some(0.0),
                ),
            ),
            (
                "notifications.push".to_string(),
                seeded_queue(
                    "/",
                    "notifications.push",
                    "running",
                    true,
                    42,
                    5,
                    3,
                    Some(9.3),
                    Some(8.9),
                ),
            ),
        ]),
    );
    queues.insert(
        "/payments".to_string(),
        BTreeMap::from([
            (
                "payments.authorize".to_string(),
                seeded_queue(
                    "/payments",
                    "payments.authorize",
                    "running",
                    true,
                    58,
                    4,
                    6,
                    Some(15.2),
                    Some(14.8),
                ),
            ),
            (
                "payments.retry".to_string(),
                seeded_queue(
                    "/payments",
                    "payments.retry",
                    "running",
                    true,
                    21,
                    2,
                    1,
                    Some(1.8),
                    Some(1.7),
                ),
            ),
            (
                "payments.settle".to_string(),
                seeded_queue(
                    "/payments",
                    "payments.settle",
                    "idle",
                    true,
                    0,
                    0,
                    2,
                    Some(0.0),
                    Some(0.0),
                ),
            ),
            (
                "payments.refund".to_string(),
                seeded_queue(
                    "/payments",
                    "payments.refund",
                    "running",
                    true,
                    3,
                    1,
                    1,
                    Some(0.4),
                    Some(0.4),
                ),
            ),
            (
                "dead-letter".to_string(),
                seeded_queue(
                    "/payments",
                    "dead-letter",
                    "idle",
                    true,
                    12,
                    0,
                    0,
                    None,
                    None,
                ),
            ),
        ]),
    );
    queues
}

#[allow(clippy::too_many_arguments)]
fn seeded_queue(
    vhost: &str,
    name: &str,
    state: &str,
    durable: bool,
    messages_ready: u64,
    messages_unacked: u64,
    consumers: u64,
    publish_rate: Option<f64>,
    deliver_rate: Option<f64>,
) -> DemoQueue {
    let info = QueueInfo {
        name: name.to_string(),
        vhost: vhost.to_string(),
        state: state.to_string(),
        durable,
        messages_ready,
        messages_unacked,
        consumers,
        publish_rate,
        deliver_rate,
        queue_type: None,
    };
    let messages = seed_messages(vhost, name);
    DemoQueue { info, messages }
}

fn seed_messages(vhost: &str, queue: &str) -> Vec<PeekedMessage> {
    (0..4)
        .map(|index| {
            let exchange = match queue {
                name if name.starts_with("order") => "orders.events",
                name if name.starts_with("payment") => "payments.events",
                name if name.starts_with("email") => "notifications.fanout",
                _ => "",
            };
            let app_id = match queue {
                name if name.starts_with("order") => "orders-service",
                name if name.starts_with("payment") => "payments-service",
                name if name.starts_with("email") => "notifications-worker",
                _ => "platform",
            };
            PeekedMessage {
                payload: demo_payload(vhost, queue, index).to_string(),
                payload_encoding: "string".to_string(),
                exchange: exchange.to_string(),
                routing_key: queue.to_string(),
                redelivered: index == 2,
                properties: vec![
                    ("app_id".to_string(), app_id.to_string()),
                    ("content_type".to_string(), "application/json".to_string()),
                    ("delivery_mode".to_string(), "2".to_string()),
                    (
                        "message_id".to_string(),
                        format!("msg-{}-{}-{index}", vhost_slug(vhost), queue),
                    ),
                    (
                        "timestamp".to_string(),
                        format!("2026-12-14T09:{:02}:{:02}Z", 50 + index, 11 + index * 7),
                    ),
                ],
            }
        })
        .collect()
}

fn vhost_slug(vhost: &str) -> &str {
    if vhost == "/" { "default" } else { "payments" }
}

fn demo_payload(vhost: &str, queue: &str, index: usize) -> Value {
    let sequence = 10_000 + vhost.len() as u64 * 100 + index as u64;
    match queue {
        "orders.created" => json!({
            "event": "order.created",
            "order_id": format!("ord_{sequence}"),
            "customer_id": format!("cus_{}", 4_400 + index),
            "total": 149.9 + index as f64 * 22.5,
            "currency": "TRY",
            "items": [
                {"sku": format!("SKU-{}", 2_000 + index), "quantity": 1 + index},
            ],
            "created_at": format!("2026-12-14T09:5{index}:12Z"),
        }),
        "payments.retry" => json!({
            "event": "payment.retry",
            "payment_id": format!("pay_{sequence:08x}"),
            "order_id": format!("ord_{}", 10_000 + index),
            "attempt": index + 1,
            "reason": (if index.is_multiple_of(2) { "gateway_timeout" } else { "insufficient_funds" }),
            "scheduled_at": format!("2026-12-14T10:0{index}:00Z"),
        }),
        "emails.outbound" => json!({
            "event": "email.requested",
            "template": (["order_confirmation", "password_reset", "shipping_update"][index % 3]),
            "to": format!("user{}@example.test", 1_001 + index),
            "locale": "tr-TR",
            "variables": {"order_id": format!("ord_{}", 10_000 + index)},
        }),
        "dead-letter" => json!({
            "event": "message.dead_lettered",
            "queue": if vhost == "/" { "orders.created" } else { "payments.settle" },
            "reason": "rejected",
            "payload": {"sequence": sequence},
            "death_count": index + 1,
        }),
        "notifications.push" => json!({
            "event": "notification.push",
            "device_id": format!("dev_{:06}", 88_100 + index),
            "title": "Order confirmed",
            "body": format!("Your order #{} is on its way.", 10_000 + index),
            "priority": "high",
        }),
        "payments.authorize" => json!({
            "event": "payment.authorize",
            "payment_id": format!("pay_{sequence:08x}"),
            "merchant_id": format!("mer_{}", 300 + index),
            "amount_minor": 15_000 + index as u64 * 2_500,
            "currency": "TRY",
            "card_last4": format!("{:04}", 4_242 + index),
        }),
        "payments.settle" => json!({
            "event": "payment.settle",
            "payment_id": format!("pay_{sequence:08x}"),
            "batch_id": format!("batch-2026-12-14-{}", index + 1),
            "amount_minor": 48_250 + index as u64 * 1_100,
        }),
        "payments.refund" => json!({
            "event": "payment.refund",
            "refund_id": format!("ref_{sequence:08x}"),
            "payment_id": format!("pay_{:08x}", sequence - 10),
            "amount_minor": 4_900 + index as u64 * 950,
            "reason": "customer_request",
        }),
        _ => json!({
            "event": "demo.message",
            "queue": queue,
            "sequence": sequence,
        }),
    }
}

/// Lock helper that ignores poisoning.
fn lock_state(state: &Mutex<DemoRabbitState>) -> std::sync::MutexGuard<'_, DemoRabbitState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Demo RabbitMQ connection.
struct DemoRabbitConnection {
    id: Uuid,
    read_only: bool,
    state: Arc<Mutex<DemoRabbitState>>,
}

impl DemoRabbitConnection {
    fn unknown_vhost(vhost: &str) -> CoreError {
        CoreError::Provider(format!("RabbitMQ virtual host `{vhost}` was not found"))
    }
}

#[async_trait]
impl ConnectionProvider for DemoRabbitConnection {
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
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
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
impl QueueProvider for DemoRabbitConnection {
    async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
        Ok(lock_state(&self.state).vhosts.clone())
    }

    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
        let state = lock_state(&self.state);
        let queues = state
            .queues
            .get(vhost)
            .ok_or_else(|| Self::unknown_vhost(vhost))?;
        Ok(queues.values().map(|queue| queue.info.clone()).collect())
    }

    async fn list_exchanges(&self, vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
        let state = lock_state(&self.state);
        let exchanges = state
            .exchanges
            .get(vhost)
            .ok_or_else(|| Self::unknown_vhost(vhost))?;
        let mut exchanges = exchanges.clone();
        exchanges.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(exchanges)
    }

    async fn peek_messages(
        &self,
        vhost: &str,
        queue: &str,
        count: usize,
    ) -> CoreResult<Vec<PeekedMessage>> {
        let state = lock_state(&self.state);
        let queues = state
            .queues
            .get(vhost)
            .ok_or_else(|| Self::unknown_vhost(vhost))?;
        let queue = queues.get(queue).ok_or_else(|| {
            CoreError::Provider(format!(
                "RabbitMQ queue `{queue}` was not found in vhost `{vhost}`"
            ))
        })?;
        let count = count.min(PEEK_LIMIT);
        Ok(queue.messages.iter().take(count).cloned().collect())
    }

    async fn publish_message(
        &self,
        vhost: &str,
        exchange: &str,
        request: PublishRequest,
    ) -> CoreResult<PublishOutcome> {
        ensure_writable(self.read_only)?;

        let mut state = lock_state(&self.state);
        if !state.vhosts.iter().any(|known| known == vhost) {
            return Err(Self::unknown_vhost(vhost));
        }
        let requested_exchange = exchange.trim();
        let resolved_exchange = if requested_exchange.is_empty() {
            "amq.default"
        } else {
            requested_exchange
        };
        let exchange_info = state
            .exchanges
            .get(vhost)
            .and_then(|exchanges| exchanges.iter().find(|info| info.name == resolved_exchange))
            .cloned()
            .ok_or_else(|| {
                CoreError::Provider(format!(
                    "RabbitMQ exchange `{resolved_exchange}` was not found in vhost `{vhost}`"
                ))
            })?;

        let target_queues: Vec<String> = {
            let queues = state
                .queues
                .get(vhost)
                .ok_or_else(|| Self::unknown_vhost(vhost))?;
            if exchange_info.kind == "fanout" {
                queues.keys().cloned().collect()
            } else if queues.contains_key(&request.routing_key) {
                vec![request.routing_key.clone()]
            } else {
                Vec::new()
            }
        };
        if target_queues.is_empty() {
            return Ok(PublishOutcome { routed: false });
        }

        state.publish_counter += 1;
        let counter = state.publish_counter;
        let mut properties = Vec::new();
        if let Some(content_type) = request.content_type {
            properties.push(("content_type".to_string(), content_type));
        }
        if !request.headers.is_empty() {
            let headers: serde_json::Map<String, Value> = request
                .headers
                .iter()
                .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                .collect();
            if let Ok(rendered) = serde_json::to_string(&Value::Object(headers)) {
                properties.push(("headers".to_string(), rendered));
            }
        }
        properties.push(("delivery_mode".to_string(), "2".to_string()));
        properties.push(("message_id".to_string(), format!("msg-{counter:08x}")));
        properties.push(("timestamp".to_string(), "2026-12-14T10:15:00Z".to_string()));
        properties.sort_by(|left, right| left.0.cmp(&right.0));

        let message = PeekedMessage {
            payload: request.payload,
            payload_encoding: "string".to_string(),
            exchange: requested_exchange.to_string(),
            routing_key: request.routing_key,
            redelivered: false,
            properties,
        };

        if let Some(queues) = state.queues.get_mut(vhost) {
            for name in target_queues {
                if let Some(queue) = queues.get_mut(&name) {
                    queue.messages.push(message.clone());
                    queue.info.messages_ready = queue.info.messages_ready.saturating_add(1);
                }
            }
        }
        Ok(PublishOutcome { routed: true })
    }
}

#[async_trait]
impl ResourceProvider for DemoRabbitConnection {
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

        let state = lock_state(&self.state);
        Ok(state
            .vhosts
            .iter()
            .map(|vhost| {
                let queue_count = state.queues.get(vhost).map(BTreeMap::len).unwrap_or(0);
                ResourceSummary {
                    reference: ResourceRef {
                        kind: ResourceKind::Other(VHOST_LABEL.to_string()),
                        namespace: None,
                        name: vhost.clone(),
                    },
                    status: None,
                    level: StatusLevel::Ok,
                    detail: Some(format!("{queue_count} queues")),
                    age: None,
                    containers: Vec::new(),
                }
            })
            .collect())
    }

    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
        if reference.kind != ResourceKind::Other(VHOST_LABEL.to_string()) {
            return Err(CoreError::Unsupported(
                "RabbitMQ only exposes vhost resources for inspection",
            ));
        }

        let state = lock_state(&self.state);
        if !state.vhosts.iter().any(|vhost| vhost == &reference.name) {
            return Err(Self::unknown_vhost(&reference.name));
        }
        let queues = state.queues.get(&reference.name);
        let queue_count = queues.map(BTreeMap::len).unwrap_or(0);
        let messages: u64 = queues
            .into_iter()
            .flat_map(|queues| queues.values())
            .map(|queue| {
                queue
                    .info
                    .messages_ready
                    .saturating_add(queue.info.messages_unacked)
            })
            .sum();
        let exchanges = state
            .exchanges
            .get(&reference.name)
            .map(Vec::len)
            .unwrap_or(0);
        let yaml = serde_json::to_string_pretty(&json!({
            "name": reference.name,
            "queues": queue_count,
            "exchanges": exchanges,
            "messages": messages,
        }))?;
        Ok(ResourceDetail {
            yaml,
            describe: format!(
                "vhost: {}\nqueues: {queue_count}\nexchanges: {exchanges}\nmessages: {messages}",
                reference.name
            ),
        })
    }
}

/// Factory for the in-process demo RabbitMQ management API.
pub struct DemoRabbitMqFactory;

#[async_trait]
impl ProviderFactory for DemoRabbitMqFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::RabbitMq
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoRabbitConnection {
            id: profile.id,
            read_only: profile.read_only,
            state: Arc::new(Mutex::new(DemoRabbitState::seeded())),
        }))
    }
}

/// The RabbitMQ profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "mq-dev",
        ServiceKind::RabbitMq,
        Environment::Dev,
        "rabbitmq.dev.internal",
        AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "kestrel".to_string(),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.database = Some("/".to_string());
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
        DemoRabbitMqFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("demo connect")
    }

    #[test]
    fn mq_dev_profile_is_writable() {
        let profile = profile();
        assert_eq!(profile.name, "mq-dev");
        assert_eq!(profile.environment, Environment::Dev);
        assert!(!profile.read_only);
        assert!(profile.validate().is_ok());
    }

    #[tokio::test]
    async fn seeded_vhosts_queues_and_exchanges_are_listed() {
        let provider = connect(false).await;
        let queues = provider.clone().as_queue().expect("queue");
        assert_eq!(queues.list_vhosts().await.unwrap(), vec!["/", "/payments"]);

        let root = queues.list_queues("/").await.unwrap();
        assert_eq!(root.len(), 5);
        for name in [
            "orders.created",
            "payments.retry",
            "emails.outbound",
            "dead-letter",
        ] {
            assert!(root.iter().any(|queue| queue.name == name), "{name}");
        }
        let payments = queues.list_queues("/payments").await.unwrap();
        assert_eq!(payments.len(), 5);
        assert!(payments.iter().any(|queue| queue.name == "payments.retry"));
        assert!(
            root.iter()
                .find(|queue| queue.name == "orders.created")
                .is_some_and(|queue| queue.messages_ready == 128 && queue.consumers == 4)
        );

        let exchanges = queues.list_exchanges("/").await.unwrap();
        assert!(
            exchanges
                .iter()
                .any(|exchange| exchange.name == "orders.events")
        );
        assert!(queues.list_queues("missing").await.is_err());
    }

    #[tokio::test]
    async fn peek_returns_json_messages_without_consuming() {
        let provider = connect(false).await;
        let queues = provider.clone().as_queue().expect("queue");
        let first = queues
            .peek_messages("/", "orders.created", 3)
            .await
            .unwrap();
        assert_eq!(first.len(), 3);
        let payload: Value = serde_json::from_str(&first[0].payload).unwrap();
        assert_eq!(payload["event"], "order.created");
        assert_eq!(first[0].payload_encoding, "string");
        assert!(
            first[0]
                .properties
                .iter()
                .any(|(key, _)| key == "content_type")
        );

        let again = queues
            .peek_messages("/", "orders.created", 3)
            .await
            .unwrap();
        assert_eq!(again.len(), 3);
    }

    #[tokio::test]
    async fn publish_routes_updates_ready_count_and_requires_writable() {
        let provider = connect(false).await;
        let queues = provider.clone().as_queue().expect("queue");
        let outcome = queues
            .publish_message(
                "/",
                "",
                PublishRequest {
                    routing_key: "orders.created".to_string(),
                    payload: "{\"hello\":\"kestrel\"}".to_string(),
                    headers: vec![("trace".to_string(), "abc".to_string())],
                    content_type: Some("application/json".to_string()),
                },
            )
            .await
            .unwrap();
        assert!(outcome.routed);
        let messages = queues
            .peek_messages("/", "orders.created", 10)
            .await
            .unwrap();
        assert!(
            messages
                .iter()
                .any(|message| message.payload.contains("kestrel"))
        );
        let queue = queues
            .list_queues("/")
            .await
            .unwrap()
            .into_iter()
            .find(|queue| queue.name == "orders.created")
            .unwrap();
        assert_eq!(queue.messages_ready, 129);

        let unrouted = queues
            .publish_message(
                "/",
                "orders.events",
                PublishRequest {
                    routing_key: "missing".to_string(),
                    payload: "{}".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .unwrap();
        assert!(!unrouted.routed);

        let read_only = connect(true).await;
        let read_only_queues = read_only.clone().as_queue().expect("queue");
        let err = read_only_queues
            .publish_message(
                "/",
                "",
                PublishRequest {
                    routing_key: "orders.created".to_string(),
                    payload: "{}".to_string(),
                    headers: Vec::new(),
                    content_type: None,
                },
            )
            .await
            .expect_err("read-only publish must fail");
        assert!(matches!(err, CoreError::ReadOnlyViolation(_)));
    }

    #[tokio::test]
    async fn resource_browser_lists_vhosts() {
        let provider = connect(false).await;
        let resources = provider.clone().as_resources().expect("resources");
        assert_eq!(
            resources.root_kinds(),
            &[ResourceKind::Other("VHost".to_string())]
        );
        let vhosts = resources
            .list(&ResourceKind::Other("VHost".to_string()), None)
            .await
            .unwrap();
        assert_eq!(vhosts.len(), 2);
        let detail = resources.inspect(&vhosts[0].reference).await.unwrap();
        assert!(detail.yaml.contains("\"name\": \"/\""));
        assert!(detail.describe.contains("queues: 5"));
    }
}
