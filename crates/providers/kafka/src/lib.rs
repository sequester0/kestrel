//! Read-only Apache Kafka browser.
mod auth;
mod records;
mod wire;

use async_trait::async_trait;
use kafka_protocol::messages::{
    FetchRequest, ListOffsetsRequest, MetadataRequest, MetadataResponse, TopicName,
    fetch_request::{FetchPartition, FetchTopic},
    fetch_response::PartitionData,
    list_offsets_request::{ListOffsetsPartition, ListOffsetsTopic},
    metadata_request::MetadataRequestTopic,
    metadata_response::MetadataResponsePartition,
};
use kestrel_core::{
    AuthMethod, ConnectionProfile, ConnectionProvider, CoreError, CoreResult, KafkaPage,
    KafkaPartition, KafkaProvider, KafkaSeek, ProviderFactory, ResourceDetail, ResourceKind,
    ResourceProvider, ResourceRef, ResourceSummary, SecretStore, ServiceKind, TlsMode,
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use wire::{Broker, invalid};

pub struct KafkaFactory;

#[async_trait]
impl ProviderFactory for KafkaFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Kafka
    }
    async fn connect(
        &self,
        profile: &ConnectionProfile,
        secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        profile.validate()?;
        let AuthMethod::Kafka { settings } = &profile.auth else {
            return Err(invalid());
        };
        let tls = if profile.tls == TlsMode::VerifyFull {
            Some(wire::tls(settings)?)
        } else {
            None
        };
        Ok(Arc::new(Kafka {
            id: profile.id,
            bootstrap: profile.kafka_brokers()?,
            tls,
            auth: auth::Auth::new((**settings).clone(), secrets.as_ref())?,
            closed: CancellationToken::new(),
            kinds: [ResourceKind::Other("Topic".into())],
        }))
    }
}

struct Kafka {
    id: Uuid,
    bootstrap: Vec<(String, u16)>,
    tls: Option<Arc<rustls::ClientConfig>>,
    auth: auth::Auth,
    closed: CancellationToken,
    kinds: [ResourceKind; 1],
}

#[async_trait]
impl ConnectionProvider for Kafka {
    fn id(&self) -> Uuid {
        self.id
    }
    fn kind(&self) -> ServiceKind {
        ServiceKind::Kafka
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn test_connection(&self) -> CoreResult<()> {
        self.run(self.metadata(None)).await.map(|_| ())
    }
    async fn disconnect(&self) -> CoreResult<()> {
        self.closed.cancel();
        Ok(())
    }
    fn as_kafka(self: Arc<Self>) -> Option<Arc<dyn KafkaProvider>> {
        Some(self)
    }
    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }
}

fn check(code: i16) -> CoreResult<()> {
    match code {
        0 => Ok(()),
        3 => Err(CoreError::Query(
            "Kafka topic or partition no longer exists".into(),
        )),
        29 | 31 => Err(CoreError::Auth("Kafka access denied".into())),
        1 | 5 | 6 | 74 | 75 => Err(CoreError::Connection(
            "Kafka partition leader or offset changed".into(),
        )),
        _ => Err(CoreError::Provider(format!("Kafka broker error {code}"))),
    }
}

impl Kafka {
    async fn run<T>(
        &self,
        operation: impl std::future::Future<Output = CoreResult<T>>,
    ) -> CoreResult<T> {
        tokio::select! {
            biased;
            _ = self.closed.cancelled() => Err(CoreError::Cancelled),
            result = tokio::time::timeout(Duration::from_secs(30),operation) => result.map_err(|_|CoreError::Timeout)?,
        }
    }

    async fn broker(&self, address: &(String, u16)) -> CoreResult<Broker> {
        let mut broker = Broker::connect(address, self.tls.as_ref()).await?;
        self.auth.login(&mut broker).await?;
        Ok(broker)
    }

    async fn metadata(&self, topic: Option<&str>) -> CoreResult<MetadataResponse> {
        let request = MetadataRequest::default()
            .with_allow_auto_topic_creation(false)
            .with_topics(topic.map(|name| {
                vec![
                    MetadataRequestTopic::default()
                        .with_name(Some(TopicName(name.to_owned().into()))),
                ]
            }));
        let mut error = invalid();
        for address in &self.bootstrap {
            let result = tokio::time::timeout(Duration::from_secs(10), async {
                let mut broker = self.broker(address).await?;
                let response = broker.request(&request, 4, 12).await?;
                check(response.error_code)?;
                Ok(response)
            })
            .await;
            match result {
                Ok(Ok(response)) => return Ok(response),
                Ok(Err(err)) => error = err,
                Err(_) => error = CoreError::Timeout,
            }
        }
        Err(error)
    }

    async fn topic(
        &self,
        name: &str,
    ) -> CoreResult<(MetadataResponse, Vec<MetadataResponsePartition>)> {
        let mut metadata = self.metadata(Some(name)).await?;
        let topic = metadata.topics.pop().ok_or_else(invalid)?;
        check(topic.error_code)?;
        if topic.name.as_ref().map(|t| t.0.as_str()) != Some(name) {
            return Err(invalid());
        }
        Ok((metadata, topic.partitions))
    }

    async fn leader(
        &self,
        metadata: &MetadataResponse,
        partition: &MetadataResponsePartition,
    ) -> CoreResult<Broker> {
        check(partition.error_code)?;
        let leader = metadata
            .brokers
            .iter()
            .find(|b| b.node_id == partition.leader_id)
            .ok_or_else(|| CoreError::Connection("Kafka partition leader unavailable".into()))?;
        let port = u16::try_from(leader.port).map_err(|_| invalid())?;
        self.broker(&(leader.host.to_string(), port)).await
    }

    async fn describe(&self, name: &str) -> CoreResult<Vec<KafkaPartition>> {
        let (metadata, partitions) = self.topic(name).await?;
        let mut result = Vec::new();
        for broker in &metadata.brokers {
            let group = partitions
                .iter()
                .filter(|p| p.leader_id == broker.node_id)
                .collect::<Vec<_>>();
            if group.is_empty() {
                continue;
            }
            let mut connection = self.leader(&metadata, group[0]).await?;
            let ids = group.iter().map(|p| p.partition_index).collect::<Vec<_>>();
            let earliest = offsets(&mut connection, name, &ids, -2).await?;
            let latest = offsets(&mut connection, name, &ids, -1).await?;
            for partition in group {
                check(partition.error_code)?;
                let id = partition.partition_index;
                result.push(KafkaPartition {
                    id,
                    leader: partition.leader_id.0,
                    replicas: partition.replica_nodes.iter().map(|n| n.0).collect(),
                    earliest: *earliest.get(&id).ok_or_else(invalid)?,
                    latest: *latest.get(&id).ok_or_else(invalid)?,
                });
            }
        }
        if result.len() != partitions.len() {
            return Err(CoreError::Connection(
                "Kafka partition leader unavailable".into(),
            ));
        }
        result.sort_by_key(|p| p.id);
        Ok(result)
    }

    async fn page(&self, name: &str, id: i32, seek: KafkaSeek) -> CoreResult<KafkaPage> {
        let (metadata, partitions) = self.topic(name).await?;
        let partition = partitions
            .iter()
            .find(|p| p.partition_index == id)
            .ok_or_else(|| CoreError::Query("Unknown Kafka partition".into()))?;
        let mut broker = self.leader(&metadata, partition).await?;
        let earliest = offset(&mut broker, name, id, -2).await?;
        let latest = offset(&mut broker, name, id, -1).await?;
        if earliest < 0 || latest < earliest {
            return Err(invalid());
        }
        let mut page = KafkaPage {
            records: Vec::new(),
            next_offset: None,
            truncated: false,
        };
        if earliest == latest {
            return Ok(page);
        }
        let tail = seek == KafkaSeek::Latest;
        let mut start = match seek {
            KafkaSeek::Latest => (latest - 100).max(earliest),
            KafkaSeek::Offset(n) if n >= 0 => n.max(earliest),
            KafkaSeek::TimestampMillis(t) if t >= 0 => {
                let found = offset(&mut broker, name, id, t).await?;
                if found < 0 {
                    return Ok(page);
                }
                found.max(earliest)
            }
            _ => {
                return Err(CoreError::Query(
                    "Enter a nonnegative offset or Unix timestamp".into(),
                ));
            }
        };
        let mut cursor = start;
        let mut payload_bytes = 0;
        // Compaction can leave holes. Widen the tail window only when the first
        // window contained fewer than 100 actual records.
        loop {
            if cursor >= latest {
                return Ok(page);
            }
            let data = fetch(&mut broker, name, id, cursor).await?;
            let (records, next) = records::decode(
                data.records.unwrap_or_default(),
                cursor,
                latest.min(data.last_stable_offset),
                data.aborted_transactions.as_deref().unwrap_or_default(),
            )?;
            for record in records {
                let size = records::payload_size(&record);
                if !tail && (page.records.len() == 100 || payload_bytes + size > records::MAX_BYTES)
                {
                    page.next_offset = Some(record.offset);
                    page.truncated = page.records.len() < 100;
                    return Ok(page);
                }
                payload_bytes += size;
                page.records.push(record);
            }
            if tail {
                let mut discard = page.records.len().saturating_sub(100);
                for record in &page.records[..discard] {
                    payload_bytes -= records::payload_size(record);
                }
                while payload_bytes > records::MAX_BYTES {
                    payload_bytes -= records::payload_size(&page.records[discard]);
                    discard += 1;
                    page.truncated = true;
                }
                page.records.drain(..discard);
            }
            if next <= cursor || next >= latest {
                if tail && !page.truncated && page.records.len() < 100 && start > earliest {
                    start = latest
                        .saturating_sub((latest - start).saturating_mul(2))
                        .max(earliest);
                    cursor = start;
                    page.records.clear();
                    payload_bytes = 0;
                    continue;
                }
                return Ok(page);
            }
            cursor = next;
            if !tail && page.records.len() == 100 {
                page.next_offset = Some(cursor);
                return Ok(page);
            }
        }
    }
}

async fn offsets(
    broker: &mut Broker,
    name: &str,
    ids: &[i32],
    time: i64,
) -> CoreResult<std::collections::HashMap<i32, i64>> {
    let partitions = ids
        .iter()
        .map(|id| {
            ListOffsetsPartition::default()
                .with_partition_index(*id)
                .with_timestamp(time)
        })
        .collect();
    let request = ListOffsetsRequest::default()
        .with_isolation_level(1)
        .with_replica_id((-1).into())
        .with_topics(vec![
            ListOffsetsTopic::default()
                .with_name(TopicName(name.to_owned().into()))
                .with_partitions(partitions),
        ]);
    let response = broker.request(&request, 2, 7).await?;
    let topic = response
        .topics
        .into_iter()
        .find(|t| t.name.0.as_str() == name)
        .ok_or_else(invalid)?;
    topic
        .partitions
        .into_iter()
        .map(|p| {
            check(p.error_code)?;
            Ok((p.partition_index, p.offset))
        })
        .collect()
}

async fn offset(broker: &mut Broker, name: &str, id: i32, time: i64) -> CoreResult<i64> {
    offsets(broker, name, &[id], time)
        .await?
        .remove(&id)
        .ok_or_else(invalid)
}

async fn fetch(broker: &mut Broker, name: &str, id: i32, start: i64) -> CoreResult<PartitionData> {
    let partition = FetchPartition::default()
        .with_partition(id)
        .with_fetch_offset(start)
        .with_partition_max_bytes(2 * 1024 * 1024);
    let topic = FetchTopic::default()
        .with_topic(TopicName(name.to_owned().into()))
        .with_partitions(vec![partition]);
    let request = FetchRequest::default()
        .with_isolation_level(1)
        .with_max_bytes(2 * 1024 * 1024)
        .with_max_wait_ms(350)
        .with_min_bytes(1)
        .with_topics(vec![topic]);
    let response = broker.request(&request, 4, 12).await?;
    check(response.error_code)?;
    let topic = response
        .responses
        .into_iter()
        .find(|t| t.topic.0.as_str() == name)
        .ok_or_else(invalid)?;
    let partition = topic
        .partitions
        .into_iter()
        .find(|p| p.partition_index == id)
        .ok_or_else(invalid)?;
    check(partition.error_code)?;
    Ok(partition)
}

#[async_trait]
impl KafkaProvider for Kafka {
    async fn list_topics(&self) -> CoreResult<Vec<String>> {
        let mut names = self
            .run(self.metadata(None))
            .await?
            .topics
            .into_iter()
            .filter(|t| t.error_code == 0)
            .filter_map(|t| t.name.map(|n| n.0.to_string()))
            .collect::<Vec<_>>();
        names.sort();
        Ok(names)
    }

    async fn partitions(&self, topic: &str) -> CoreResult<Vec<KafkaPartition>> {
        self.run(async {
            match self.describe(topic).await {
                Err(CoreError::Connection(_)) => self.describe(topic).await,
                result => result,
            }
        })
        .await
    }

    async fn records(&self, topic: &str, partition: i32, seek: KafkaSeek) -> CoreResult<KafkaPage> {
        self.run(async {
            match self.page(topic, partition, seek).await {
                Err(CoreError::Connection(_)) => self.page(topic, partition, seek).await,
                result => result,
            }
        })
        .await
    }
}

#[async_trait]
impl ResourceProvider for Kafka {
    fn root_kinds(&self) -> &[ResourceKind] {
        &self.kinds
    }
    fn child_kinds(&self, _: &ResourceKind) -> &[ResourceKind] {
        &[]
    }
    async fn list(
        &self,
        kind: &ResourceKind,
        namespace: Option<&str>,
    ) -> CoreResult<Vec<ResourceSummary>> {
        if kind != &self.kinds[0] || namespace.is_some() {
            return Err(CoreError::Unsupported("Expected a Kafka topic"));
        }
        Ok(self
            .list_topics()
            .await?
            .into_iter()
            .map(|name| ResourceSummary {
                reference: ResourceRef {
                    kind: kind.clone(),
                    namespace: None,
                    name,
                },
                status: None,
                level: Default::default(),
                detail: None,
                age: None,
                containers: Vec::new(),
            })
            .collect())
    }
    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
        let partitions = self.partitions(&reference.name).await?;
        Ok(ResourceDetail {
            yaml: String::new(),
            describe: format!("{} partitions", partitions.len()),
        })
    }
}
