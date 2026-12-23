//! Live smoke test against a real RabbitMQ management API.
//!
//! Run with:
//!
//! ```text
//! KESTREL_TEST_RABBITMQ_URL=http://127.0.0.1:15672 \
//!   cargo test -p kestrel-provider-rabbitmq --test live -- --ignored
//! ```
//!
//! `KESTREL_TEST_RABBITMQ_USER`/`KESTREL_TEST_RABBITMQ_PASSWORD` default to `guest`/`guest`.

use std::env;
use std::sync::Arc;

use kestrel_core::{
    AuthMethod, ConnectionProfile, Environment, InMemorySecretStore, ProviderFactory,
    PublishRequest, ResourceKind, SecretKey, SecretStore, ServiceKind,
};
use kestrel_provider_http::reqwest;
use kestrel_provider_rabbitmq::RabbitMqProviderFactory;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires a live RabbitMQ management API (set KESTREL_TEST_RABBITMQ_URL)"]
async fn live_rabbitmq_roundtrip() {
    let Ok(url) = env::var("KESTREL_TEST_RABBITMQ_URL") else {
        return;
    };
    let url = url.trim().trim_end_matches('/').to_string();
    if url.is_empty() {
        return;
    }
    let username = env::var("KESTREL_TEST_RABBITMQ_USER").unwrap_or_else(|_| "guest".to_string());
    let password =
        env::var("KESTREL_TEST_RABBITMQ_PASSWORD").unwrap_or_else(|_| "guest".to_string());

    let profile = ConnectionProfile::new(
        "live-rabbit",
        ServiceKind::RabbitMq,
        Environment::Dev,
        url.clone(),
        AuthMethod::Credentials {
            username: username.clone(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        },
    );
    let store = InMemorySecretStore::new();
    store
        .set(
            profile
                .auth
                .secret_key()
                .expect("credentials store a secret"),
            &password,
        )
        .expect("store secret");

    let provider = RabbitMqProviderFactory
        .connect(&profile, Arc::new(store))
        .await
        .expect("connect");
    provider.test_connection().await.expect("overview");

    let queue_api = provider.clone().as_queue().expect("queue capability");
    let vhosts = queue_api.list_vhosts().await.expect("list vhosts");
    assert!(vhosts.iter().any(|vhost| vhost == "/"));

    let queue_name = format!("kestrel-live-{}", Uuid::new_v4());
    let queue_url = format!("{url}/api/queues/%2F/{queue_name}");
    let http = reqwest::Client::new();
    let declared = http
        .put(&queue_url)
        .basic_auth(&username, Some(&password))
        .json(&serde_json::json!({"durable": false, "auto_delete": true}))
        .send()
        .await
        .expect("declare queue");
    assert!(
        declared.status().is_success(),
        "queue declaration failed: {}",
        declared.status()
    );

    let outcome = queue_api
        .publish_message(
            "/",
            "",
            PublishRequest {
                routing_key: queue_name.clone(),
                payload: "{\"hello\": 1}".to_string(),
                headers: vec![("trace".to_string(), "abc".to_string())],
                content_type: Some("application/json".to_string()),
            },
        )
        .await
        .expect("publish");
    assert!(outcome.routed);

    let queues = queue_api.list_queues("/").await.expect("list queues");
    let declared_queue = queues
        .iter()
        .find(|queue| queue.name == queue_name)
        .expect("declared queue is listed");
    assert_eq!(declared_queue.vhost, "/");
    assert!(!declared_queue.durable);
    assert_eq!(declared_queue.consumers, 0);

    let exchanges = queue_api.list_exchanges("/").await.expect("list exchanges");
    assert!(
        exchanges
            .iter()
            .any(|exchange| exchange.name == "amq.direct"),
        "the default amq.direct exchange must be listed"
    );

    // Peeking requeues the message, so the same message stays visible.
    for _ in 0..2 {
        let messages = queue_api
            .peek_messages("/", &queue_name, 10)
            .await
            .expect("peek messages");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].payload, "{\"hello\": 1}");
        assert_eq!(messages[0].payload_encoding, "string");
        assert_eq!(messages[0].routing_key, queue_name);
        assert!(
            messages[0]
                .properties
                .iter()
                .any(|(key, value)| { key == "content_type" && value == "application/json" })
        );
        assert!(
            messages[0]
                .properties
                .iter()
                .any(|(key, _)| key == "headers")
        );
    }

    // Management API statistics are refreshed periodically, so poll briefly for the message
    // counter instead of assuming it is updated within the publish round-trip.
    let mut ready = 0;
    for _ in 0..20 {
        let queues = queue_api.list_queues("/").await.expect("list queues");
        ready = queues
            .iter()
            .find(|queue| queue.name == queue_name)
            .map_or(0, |queue| queue.messages_ready);
        if ready >= 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert_eq!(ready, 1, "the published message must be reported as ready");

    let resources = provider.clone().as_resources().expect("resource browsing");
    let listed = resources
        .list(&ResourceKind::Other("VHost".to_string()), None)
        .await
        .expect("list resources");
    assert!(
        listed.iter().any(|summary| summary.reference.name == "/"),
        "the default vhost must be listed as a resource"
    );
    let inspected = resources
        .inspect(&listed[0].reference)
        .await
        .expect("inspect vhost");
    assert!(!inspected.yaml.is_empty());

    let deleted = http
        .delete(&queue_url)
        .basic_auth(&username, Some(&password))
        .send()
        .await
        .expect("delete queue");
    assert!(deleted.status().is_success());
}
