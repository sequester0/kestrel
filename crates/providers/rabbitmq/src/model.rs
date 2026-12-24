//! Deserialization of RabbitMQ management API records and their conversion into Kestrel's
//! provider-neutral queue types.
//!
//! The management API omits `message_stats` while a queue has never received or delivered a
//! message, and older brokers omit individual rate blocks. Every optional field is therefore
//! modelled with `Option`/`#[serde(default)]` rather than assumed present.

use kestrel_core::{
    ExchangeInfo, PeekedMessage, QueueBindingInfo, QueueConsumerInfo, QueueDetails, QueueInfo,
};
use serde::Deserialize;
use serde_json::{Map, Value};

/// One entry of `GET /api/vhosts`.
#[derive(Debug, Clone, Deserialize)]
pub struct VHostRecord {
    /// Virtual host name (`/` for the default).
    pub name: String,
}

/// One entry of `GET /api/queues/{vhost}`.
#[derive(Debug, Clone, Deserialize)]
pub struct QueueRecord {
    /// Queue name.
    #[serde(default)]
    pub name: String,
    /// Virtual host the queue belongs to.
    #[serde(default)]
    pub vhost: String,
    /// Broker state (`running`, `idle`, ...).
    #[serde(default)]
    pub state: String,
    /// Queue type (`classic`, `quorum`, `stream`); `type` is a Rust keyword.
    #[serde(rename = "type", default)]
    pub queue_type: Option<String>,
    /// Whether the queue survives a broker restart.
    #[serde(default)]
    pub durable: bool,
    /// Messages waiting to be delivered.
    #[serde(default)]
    pub messages_ready: u64,
    /// Messages delivered but not yet acknowledged.
    #[serde(default)]
    pub messages_unacknowledged: u64,
    /// Number of attached consumers.
    #[serde(default)]
    pub consumers: u64,
    /// Publish/deliver counters and rates; absent until the queue sees traffic.
    #[serde(default)]
    pub message_stats: Option<MessageStats>,
}

impl QueueRecord {
    /// Converts the record into the provider-neutral representation.
    ///
    /// `fallback_vhost` is used when the broker omitted the `vhost` field (for example with a
    /// narrowed `columns` selection).
    pub fn into_info(self, fallback_vhost: &str) -> QueueInfo {
        let publish_rate = self
            .message_stats
            .as_ref()
            .and_then(|stats| stats.publish_details.as_ref())
            .map(|details| details.rate);
        let deliver_rate = self
            .message_stats
            .as_ref()
            .and_then(|stats| stats.deliver_get_details.as_ref())
            .map(|details| details.rate);

        QueueInfo {
            name: self.name,
            vhost: if self.vhost.is_empty() {
                fallback_vhost.to_string()
            } else {
                self.vhost
            },
            state: self.state,
            durable: self.durable,
            messages_ready: self.messages_ready,
            messages_unacked: self.messages_unacknowledged,
            consumers: self.consumers,
            publish_rate,
            deliver_rate,
            queue_type: self
                .queue_type
                .map(|queue_type| queue_type.trim().to_string())
                .filter(|queue_type| !queue_type.is_empty()),
        }
    }
}

/// `message_stats` block of a queue.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessageStats {
    /// Publish rate details.
    #[serde(default)]
    pub publish_details: Option<RateDetails>,
    /// Deliver/get rate details.
    #[serde(default)]
    pub deliver_get_details: Option<RateDetails>,
    /// Acknowledgement rate details.
    #[serde(default)]
    pub ack_details: Option<RateDetails>,
}

/// `*_details` block holding a per-second rate.
#[derive(Debug, Clone, Deserialize)]
pub struct RateDetails {
    /// Messages per second.
    pub rate: f64,
}

/// Detailed queue record returned by `GET /api/queues/{vhost}/{queue}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct QueueDetailsRecord {
    /// Queue name.
    #[serde(default)]
    pub name: String,
    /// Virtual host the queue belongs to.
    #[serde(default)]
    pub vhost: String,
    /// Queue type (`classic`, `quorum`, `stream`); `type` is a Rust keyword.
    #[serde(rename = "type", default)]
    pub queue_type: Option<String>,
    /// Broker state (`running`, `idle`, ...).
    #[serde(default)]
    pub state: Option<String>,
    /// Messages waiting to be delivered.
    #[serde(default)]
    pub messages_ready: u64,
    /// Messages delivered but not yet acknowledged.
    #[serde(default)]
    pub messages_unacknowledged: u64,
    /// Publish/deliver/ack counters and rates.
    #[serde(default)]
    pub message_stats: Option<MessageStats>,
    /// Policy applied to the queue.
    #[serde(default)]
    pub policy: Option<String>,
    /// Queue arguments (`x-queue-type`, dead-letter settings, ...).
    #[serde(default)]
    pub arguments: Map<String, Value>,
    /// Consumers attached to the queue.
    #[serde(default)]
    pub consumer_details: Vec<ConsumerDetailsRecord>,
}

/// One entry of a queue record's `consumer_details`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConsumerDetailsRecord {
    /// Consumer tag.
    #[serde(default)]
    pub consumer_tag: String,
    /// Channel details of the consumer.
    #[serde(default)]
    pub channel_details: Option<ChannelDetailsRecord>,
    /// Prefetch count configured on the consumer channel.
    #[serde(default)]
    pub prefetch_count: Option<u32>,
    /// Whether deliveries on this consumer require acknowledgement.
    #[serde(default)]
    pub ack_required: bool,
}

/// Channel details nested under a consumer record.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelDetailsRecord {
    /// Channel name.
    #[serde(default)]
    pub name: String,
    /// Peer host of the connection owning the channel.
    #[serde(default)]
    pub peer_host: Option<String>,
}

/// One entry of `GET /api/queues/{vhost}/{queue}/bindings`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BindingRecord {
    /// Source exchange name.
    #[serde(default)]
    pub source: String,
    /// Routing key of the binding.
    #[serde(default)]
    pub routing_key: String,
}

impl QueueDetailsRecord {
    /// Converts the record and its bindings into the provider-neutral representation.
    pub fn into_details(
        self,
        fallback_vhost: &str,
        fallback_name: &str,
        bindings: Vec<BindingRecord>,
    ) -> QueueDetails {
        let queue_type =
            non_empty(self.queue_type).or_else(|| argument_text(&self.arguments, "x-queue-type"));
        let state = non_empty(self.state);
        let publish_rate = self
            .message_stats
            .as_ref()
            .and_then(|stats| stats.publish_details.as_ref())
            .map(|details| details.rate);
        let deliver_rate = self
            .message_stats
            .as_ref()
            .and_then(|stats| stats.deliver_get_details.as_ref())
            .map(|details| details.rate);
        let ack_rate = self
            .message_stats
            .as_ref()
            .and_then(|stats| stats.ack_details.as_ref())
            .map(|details| details.rate);
        let policy = non_empty(self.policy);
        let dead_letter_exchange = argument_text(&self.arguments, "x-dead-letter-exchange");
        let dead_letter_routing_key = argument_text(&self.arguments, "x-dead-letter-routing-key");

        QueueDetails {
            vhost: if self.vhost.trim().is_empty() {
                fallback_vhost.to_string()
            } else {
                self.vhost
            },
            name: if self.name.trim().is_empty() {
                fallback_name.to_string()
            } else {
                self.name
            },
            queue_type,
            state,
            messages_ready: self.messages_ready,
            messages_unacked: self.messages_unacknowledged,
            publish_rate,
            deliver_rate,
            ack_rate,
            policy,
            dead_letter_exchange,
            dead_letter_routing_key,
            consumers: self
                .consumer_details
                .into_iter()
                .map(ConsumerDetailsRecord::into_info)
                .collect(),
            bindings: bindings.into_iter().map(BindingRecord::into_info).collect(),
        }
    }
}

impl ConsumerDetailsRecord {
    /// Converts a consumer detail record into the provider-neutral representation.
    pub fn into_info(self) -> QueueConsumerInfo {
        let (channel_name, peer_host) = match self.channel_details {
            Some(details) => (details.name, non_empty(details.peer_host)),
            None => (String::new(), None),
        };
        QueueConsumerInfo {
            tag: self.consumer_tag,
            channel_name,
            peer_host,
            prefetch_count: self.prefetch_count,
            ack_required: self.ack_required,
        }
    }
}

impl BindingRecord {
    /// Converts a binding record into the provider-neutral representation.
    pub fn into_info(self) -> QueueBindingInfo {
        QueueBindingInfo {
            source: self.source,
            routing_key: self.routing_key,
        }
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn argument_text(arguments: &Map<String, Value>, key: &str) -> Option<String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// One entry of `GET /api/exchanges/{vhost}`.
#[derive(Debug, Clone, Deserialize)]
pub struct ExchangeRecord {
    /// Exchange name.
    #[serde(default)]
    pub name: String,
    /// Virtual host the exchange belongs to.
    #[serde(default)]
    pub vhost: String,
    /// Exchange type (`direct`, `fanout`, `topic`, `headers`); `type` is a Rust keyword.
    #[serde(rename = "type", default)]
    pub kind: String,
    /// Whether the exchange survives a broker restart.
    #[serde(default)]
    pub durable: bool,
    /// Whether the exchange is internal (not publishable by clients).
    #[serde(default)]
    pub internal: bool,
}

impl ExchangeRecord {
    /// Converts the record into the provider-neutral representation.
    pub fn into_info(self, fallback_vhost: &str) -> ExchangeInfo {
        ExchangeInfo {
            name: self.name,
            vhost: if self.vhost.is_empty() {
                fallback_vhost.to_string()
            } else {
                self.vhost
            },
            kind: self.kind,
            durable: self.durable,
            internal: self.internal,
        }
    }
}

/// One message returned by `POST /api/queues/{vhost}/{queue}/get`.
#[derive(Debug, Clone, Deserialize)]
pub struct MessageRecord {
    /// Message body, decoded according to `payload_encoding` by the broker.
    #[serde(default)]
    pub payload: String,
    /// Encoding of `payload` (`string` or `base64`).
    #[serde(default = "default_payload_encoding")]
    pub payload_encoding: String,
    /// Exchange the message was published to.
    #[serde(default)]
    pub exchange: String,
    /// Routing key used for the message.
    #[serde(default)]
    pub routing_key: String,
    /// Whether the broker flagged the message as redelivered.
    #[serde(default)]
    pub redelivered: bool,
    /// Message properties (content type, headers, delivery mode, ...).
    #[serde(default)]
    pub properties: Map<String, Value>,
}

impl MessageRecord {
    /// Converts the record into the provider-neutral representation, stringifying properties.
    pub fn into_peeked(self) -> PeekedMessage {
        PeekedMessage {
            payload: self.payload,
            payload_encoding: self.payload_encoding,
            exchange: self.exchange,
            routing_key: self.routing_key,
            redelivered: self.redelivered,
            properties: stringify_properties(self.properties),
        }
    }
}

/// Response of `POST /api/exchanges/{vhost}/{exchange}/publish`.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct PublishResponse {
    /// Whether the broker routed the message to at least one queue.
    #[serde(default)]
    pub routed: bool,
}

/// Flattens message properties into `(key, value)` pairs sorted by key.
///
/// String values are rendered verbatim; nested headers and other JSON values are compacted to
/// JSON text so the UI can show them in a two-column table.
pub fn stringify_properties(properties: Map<String, Value>) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = properties
        .into_iter()
        .map(|(key, value)| (key, stringify_value(&value)))
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn stringify_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn default_payload_encoding() -> String {
    "string".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_with_message_stats_maps_rates() {
        let json = r#"[
            {
                "name": "jobs",
                "vhost": "/",
                "state": "running",
                "type": "quorum",
                "durable": true,
                "messages_ready": 3,
                "messages_unacknowledged": 1,
                "consumers": 2,
                "message_stats": {
                    "publish": 120,
                    "publish_details": {"rate": 1.5},
                    "deliver_get": 80,
                    "deliver_get_details": {"rate": 0.25}
                }
            }
        ]"#;
        let records: Vec<QueueRecord> = serde_json::from_str(json).expect("queue fixture");
        assert_eq!(records.len(), 1);

        let queue = records.into_iter().next().unwrap().into_info("/");
        assert_eq!(queue.name, "jobs");
        assert_eq!(queue.vhost, "/");
        assert_eq!(queue.state, "running");
        assert!(queue.durable);
        assert_eq!(queue.messages_ready, 3);
        assert_eq!(queue.messages_unacked, 1);
        assert_eq!(queue.consumers, 2);
        assert_eq!(queue.publish_rate, Some(1.5));
        assert_eq!(queue.deliver_rate, Some(0.25));
        assert_eq!(queue.queue_type.as_deref(), Some("quorum"));
        assert!(queue.is_quorum());
    }

    #[test]
    fn queue_without_message_stats_is_accepted() {
        let json = r#"[
            {
                "name": "empty",
                "vhost": "prod",
                "state": "idle",
                "durable": false,
                "messages_ready": 0,
                "messages_unacknowledged": 0,
                "consumers": 0
            }
        ]"#;
        let records: Vec<QueueRecord> = serde_json::from_str(json).expect("queue fixture");
        let queue = records.into_iter().next().unwrap().into_info("ignored");

        assert_eq!(queue.name, "empty");
        assert_eq!(queue.vhost, "prod");
        assert_eq!(queue.publish_rate, None);
        assert_eq!(queue.deliver_rate, None);
        assert_eq!(queue.queue_type, None);
        assert!(!queue.is_quorum());
    }

    #[test]
    fn queue_with_partial_message_stats_is_accepted() {
        let json = r#"[{"name": "jobs", "message_stats": {"publish_details": {"rate": 2.0}}}]"#;
        let records: Vec<QueueRecord> = serde_json::from_str(json).expect("queue fixture");
        let queue = records.into_iter().next().unwrap().into_info("/");

        assert_eq!(queue.vhost, "/", "fallback vhost fills the missing field");
        assert_eq!(queue.publish_rate, Some(2.0));
        assert_eq!(queue.deliver_rate, None);
        assert_eq!(queue.state, "");
    }

    #[test]
    fn exchange_fixture_maps_type_and_flags() {
        let json = r#"[
            {
                "name": "amq.direct",
                "vhost": "/",
                "type": "direct",
                "durable": true,
                "internal": false
            },
            {
                "name": "events",
                "vhost": "prod",
                "type": "topic",
                "durable": false,
                "internal": true
            }
        ]"#;
        let records: Vec<ExchangeRecord> = serde_json::from_str(json).expect("exchange fixture");
        let exchanges: Vec<ExchangeInfo> = records
            .into_iter()
            .map(|record| record.into_info("/"))
            .collect();

        assert_eq!(exchanges.len(), 2);
        assert_eq!(exchanges[0].name, "amq.direct");
        assert_eq!(exchanges[0].kind, "direct");
        assert!(exchanges[0].durable);
        assert!(!exchanges[0].internal);
        assert_eq!(exchanges[1].vhost, "prod");
        assert_eq!(exchanges[1].kind, "topic");
        assert!(exchanges[1].internal);
    }

    #[test]
    fn peeked_message_fixture_stringifies_properties() {
        let json = r#"[
            {
                "payload": "{\"id\": 1}",
                "payload_encoding": "string",
                "exchange": "amq.direct",
                "routing_key": "jobs",
                "redelivered": true,
                "properties": {
                    "content_type": "application/json",
                    "delivery_mode": 2,
                    "headers": {"trace": "abc", "attempt": 2}
                }
            }
        ]"#;
        let records: Vec<MessageRecord> = serde_json::from_str(json).expect("message fixture");
        let message = records.into_iter().next().unwrap().into_peeked();

        assert_eq!(message.payload, "{\"id\": 1}");
        assert_eq!(message.payload_encoding, "string");
        assert_eq!(message.exchange, "amq.direct");
        assert_eq!(message.routing_key, "jobs");
        assert!(message.redelivered);

        let keys: Vec<&str> = message
            .properties
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        assert_eq!(keys, vec!["content_type", "delivery_mode", "headers"]);

        let value = |key: &str| {
            message
                .properties
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
                .unwrap_or_default()
        };
        assert_eq!(value("content_type"), "application/json");
        assert_eq!(value("delivery_mode"), "2");
        assert!(value("headers").contains("\"trace\":\"abc\""));
        assert!(value("headers").contains("\"attempt\":2"));
    }

    #[test]
    fn message_without_properties_or_encoding_uses_defaults() {
        let json = r#"[{"payload": "hello"}]"#;
        let records: Vec<MessageRecord> = serde_json::from_str(json).expect("message fixture");
        let message = records.into_iter().next().unwrap().into_peeked();

        assert_eq!(message.payload_encoding, "string");
        assert!(message.properties.is_empty());
        assert_eq!(message.exchange, "");
        assert_eq!(message.routing_key, "");
        assert!(!message.redelivered);
    }

    #[test]
    fn publish_response_reads_routed() {
        let response: PublishResponse =
            serde_json::from_str(r#"{"routed": true}"#).expect("publish fixture");
        assert!(response.routed);

        let unrouted: PublishResponse =
            serde_json::from_str(r#"{"routed": false}"#).expect("publish fixture");
        assert!(!unrouted.routed);

        let missing: PublishResponse = serde_json::from_str("{}").expect("publish fixture");
        assert!(!missing.routed);
    }

    #[test]
    fn vhost_fixture_is_parsed() {
        let records: Vec<VHostRecord> =
            serde_json::from_str(r#"[{"name": "/"}, {"name": "prod"}]"#).expect("vhost fixture");
        assert_eq!(records[0].name, "/");
        assert_eq!(records[1].name, "prod");
    }

    #[test]
    fn classic_queue_details_fixture_is_parsed() {
        let json = r#"{
            "name": "jobs",
            "vhost": "/",
            "type": "classic",
            "state": "running",
            "messages_ready": 12,
            "messages_unacknowledged": 3,
            "policy": "ha-all",
            "arguments": {
                "x-queue-type": "classic",
                "x-dead-letter-exchange": "dlx",
                "x-dead-letter-routing-key": "jobs.dead"
            },
            "message_stats": {
                "publish_details": {"rate": 4.5},
                "deliver_get_details": {"rate": 3.25},
                "ack_details": {"rate": 3.0}
            },
            "consumer_details": [{
                "consumer_tag": "consumer-1",
                "channel_details": {
                    "name": "channel-1",
                    "peer_host": "10.0.0.5"
                },
                "prefetch_count": 20,
                "ack_required": true
            }]
        }"#;
        let bindings_json = r#"[{
            "source": "amq.direct",
            "destination": "jobs",
            "destination_type": "queue",
            "routing_key": "jobs.run"
        }]"#;

        let record: QueueDetailsRecord = serde_json::from_str(json).expect("classic queue fixture");
        let bindings: Vec<BindingRecord> =
            serde_json::from_str(bindings_json).expect("bindings fixture");
        let details = record.into_details("fallback", "fallback", bindings);

        assert_eq!(details.vhost, "/");
        assert_eq!(details.name, "jobs");
        assert_eq!(details.queue_type.as_deref(), Some("classic"));
        assert_eq!(details.state.as_deref(), Some("running"));
        assert_eq!(details.messages_ready, 12);
        assert_eq!(details.messages_unacked, 3);
        assert_eq!(details.publish_rate, Some(4.5));
        assert_eq!(details.deliver_rate, Some(3.25));
        assert_eq!(details.ack_rate, Some(3.0));
        assert_eq!(details.policy.as_deref(), Some("ha-all"));
        assert_eq!(details.dead_letter_exchange.as_deref(), Some("dlx"));
        assert_eq!(
            details.dead_letter_routing_key.as_deref(),
            Some("jobs.dead")
        );
        assert_eq!(
            details.consumers,
            vec![QueueConsumerInfo {
                tag: "consumer-1".to_string(),
                channel_name: "channel-1".to_string(),
                peer_host: Some("10.0.0.5".to_string()),
                prefetch_count: Some(20),
                ack_required: true,
            }]
        );
        assert_eq!(
            details.bindings,
            vec![QueueBindingInfo {
                source: "amq.direct".to_string(),
                routing_key: "jobs.run".to_string(),
            }]
        );
    }

    #[test]
    fn quorum_queue_details_fixture_falls_back_to_queue_type_argument() {
        let json = r#"{
            "name": "orders",
            "vhost": "prod",
            "state": "idle",
            "messages_ready": 0,
            "messages_unacknowledged": 0,
            "arguments": {"x-queue-type": "quorum"},
            "consumer_details": [],
            "message_stats": {
                "ack_details": {"rate": 0.5}
            }
        }"#;

        let record: QueueDetailsRecord = serde_json::from_str(json).expect("quorum queue fixture");
        let details = record.into_details("prod", "orders", Vec::new());

        assert_eq!(details.vhost, "prod");
        assert_eq!(details.name, "orders");
        assert_eq!(details.queue_type.as_deref(), Some("quorum"));
        assert_eq!(details.state.as_deref(), Some("idle"));
        assert_eq!(details.messages_ready, 0);
        assert_eq!(details.messages_unacked, 0);
        assert_eq!(details.publish_rate, None);
        assert_eq!(details.deliver_rate, None);
        assert_eq!(details.ack_rate, Some(0.5));
        assert_eq!(details.policy, None);
        assert_eq!(details.dead_letter_exchange, None);
        assert_eq!(details.dead_letter_routing_key, None);
        assert!(details.consumers.is_empty());
        assert!(details.bindings.is_empty());
    }

    #[test]
    fn missing_queue_detail_fields_use_fallbacks() {
        let record: QueueDetailsRecord =
            serde_json::from_str(r#"{"name": ""}"#).expect("minimal queue fixture");
        let details = record.into_details("/", "jobs", Vec::new());

        assert_eq!(details.vhost, "/");
        assert_eq!(details.name, "jobs");
        assert_eq!(details.queue_type, None);
        assert_eq!(details.state, None);
        assert_eq!(details.publish_rate, None);
        assert_eq!(details.deliver_rate, None);
        assert_eq!(details.ack_rate, None);
    }
}
