//! Demo providers used by `KESTREL_DEMO=1`.
//!
//! The demo mode replaces the network providers with deterministic in-process factories so the UI
//! can be inspected without a live service. It seeds two Postgres profiles, a ClickHouse profile,
//! one Kubernetes profile, the four Phase 2 services (Redis, RabbitMQ, MinIO and Jenkins) and
//! MongoDB, and can stream realistic pod and build logs.

pub mod ai;
pub mod clickhouse;
pub mod jenkins;
pub mod kube;
pub mod minio;
pub mod mongodb;
pub mod postgres;
pub mod rabbitmq;
pub mod redis;
pub mod terminal;

pub use ai::DemoAiAssistant;
pub use clickhouse::{DEMO_QUERY as DEMO_CLICKHOUSE_QUERY, DemoClickHouseFactory};
pub use jenkins::DemoJenkinsFactory;
pub use kube::DemoKubeFactory;
pub use minio::DemoMinioFactory;
pub use mongodb::DemoMongoDbFactory;
pub use postgres::{DEMO_QUERY, DemoPostgresFactory};
pub use rabbitmq::DemoRabbitMqFactory;
pub use redis::DemoRedisFactory;
pub use terminal::DemoTerminalBackend;

use kestrel_core::ConnectionProfile;

/// Every profile seeded by the demo mode.
pub fn profiles() -> Vec<ConnectionProfile> {
    let mut profiles = postgres::profiles();
    profiles.push(clickhouse::profile());
    profiles.push(kube::profile());
    profiles.push(redis::profile());
    profiles.push(rabbitmq::profile());
    profiles.push(minio::profile());
    profiles.push(jenkins::profile());
    profiles.push(mongodb::profile());
    profiles
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::profiles;

    #[test]
    fn demo_profiles_cover_every_service_and_validate() {
        let profiles = profiles();
        assert_eq!(profiles.len(), 9);
        let names: BTreeSet<&str> = profiles
            .iter()
            .map(|profile| profile.name.as_str())
            .collect();
        let ids: BTreeSet<_> = profiles.iter().map(|profile| profile.id).collect();
        assert_eq!(
            names.len(),
            profiles.len(),
            "demo profile names must be unique"
        );
        assert_eq!(ids.len(), profiles.len(), "demo profile ids must be unique");
        for expected in [
            "score",
            "billing-prod",
            "analytics-dev",
            "prod-cluster",
            "cache-prod",
            "mq-dev",
            "storage-dev",
            "ci-dev",
            "catalog-dev",
        ] {
            assert!(names.contains(expected), "missing demo profile {expected}");
        }
        for profile in &profiles {
            profile
                .validate()
                .unwrap_or_else(|err| panic!("{} failed validation: {err}", profile.name));
        }
    }
}
