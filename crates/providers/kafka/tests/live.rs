//! Run against an existing topic with KESTREL_TEST_KAFKA_BROKERS and KESTREL_TEST_KAFKA_TOPIC.
//! Optional KESTREL_TEST_KAFKA_AUTH values are plain, scram256, scram512, bearer,
//! bearer_file or oauth. Use KESTREL_TEST_KAFKA_TLS=disable only for a plaintext listener.

use kestrel_core::{
    AuthMethod, ConnectionProfile, Environment, InMemorySecretStore, KafkaAuth, KafkaSeek,
    KafkaSettings, ProviderFactory, SecretKey, SecretStore, ServiceKind, TlsMode,
};
use kestrel_provider_kafka::KafkaFactory;
use std::{env, sync::Arc};

fn setting(name: &str) -> String {
    env::var(format!("KESTREL_TEST_KAFKA_{name}")).unwrap_or_default()
}

#[tokio::test]
#[ignore = "requires a Kafka cluster with a populated topic"]
async fn browse_existing_topic() {
    let mechanism = match setting("AUTH").as_str() {
        "" => KafkaAuth::None,
        "plain" => KafkaAuth::Plain,
        "scram256" => KafkaAuth::ScramSha256,
        "scram512" => KafkaAuth::ScramSha512,
        "bearer" => KafkaAuth::Bearer,
        "oauth" => KafkaAuth::ClientCredentials,
        "bearer_file" => KafkaAuth::BearerFile,
        _ => panic!("Unknown Kafka test mechanism"),
    };
    let store = Arc::new(InMemorySecretStore::new());
    let mut profile = ConnectionProfile::new(
        "live",
        ServiceKind::Kafka,
        Environment::Dev,
        setting("BROKERS"),
        AuthMethod::Kafka {
            settings: Box::default(),
        },
    );
    if setting("TLS") == "disable" {
        profile.tls = TlsMode::Disable;
    }
    let mut settings = KafkaSettings {
        mechanism,
        username: setting("USERNAME"),
        ca_path: setting("CA"),
        certificate_path: setting("CERT"),
        token_endpoint: setting("ENDPOINT"),
        scope: setting("SCOPE"),
        client_key_path: setting("KEY"),
        bearer_path: setting("TOKEN_FILE"),
        secret: None,
    };
    if mechanism.needs_secret() {
        let key = SecretKey::for_profile(profile.id);
        store.set(&key, &setting("SECRET")).unwrap();
        settings.secret = Some(key);
    }
    profile.auth = AuthMethod::Kafka {
        settings: Box::new(settings),
    };
    let connection = KafkaFactory.connect(&profile, store).await.unwrap();
    connection.test_connection().await.unwrap();
    assert!(connection.read_only());
    let provider = connection.clone().as_kafka().unwrap();
    let topic = setting("TOPIC");
    assert!(provider.list_topics().await.unwrap().contains(&topic));
    let partitions = provider.partitions(&topic).await.unwrap();
    let p = partitions
        .iter()
        .find(|p| p.latest > p.earliest)
        .expect("Seed the topic before running this test");
    let latest = provider
        .records(&topic, p.id, KafkaSeek::Latest)
        .await
        .unwrap();
    assert!(!latest.records.is_empty() && latest.records.len() <= 100);
    if !setting("EXPECT_LAST_OFFSET").is_empty() {
        let expected = setting("EXPECT_LAST_OFFSET").parse::<i64>().unwrap();
        assert_eq!(latest.records.last().unwrap().offset, expected);
    }
    let first = provider
        .records(&topic, p.id, KafkaSeek::Offset(p.earliest))
        .await
        .unwrap();
    assert!(first.records[0].offset >= p.earliest);
    if let Some(next) = first.next_offset {
        let page = provider
            .records(&topic, p.id, KafkaSeek::Offset(next))
            .await
            .unwrap();
        assert!(page.records[0].offset > first.records.last().unwrap().offset);
    }
    let time = first.records[0].timestamp_ms;
    let page = provider
        .records(&topic, p.id, KafkaSeek::TimestampMillis(time))
        .await
        .unwrap();
    assert!(!page.records.is_empty());
    connection.disconnect().await.unwrap();
    assert!(matches!(
        provider.list_topics().await,
        Err(kestrel_core::CoreError::Cancelled)
    ));
}
