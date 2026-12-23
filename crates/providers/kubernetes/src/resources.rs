//! [`ResourceProvider`] implementation: namespaces containing pods, deployments and services.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{Namespace, Pod, Service};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
use kestrel_core::{
    CoreError, CoreResult, LogTarget, ResourceKind, ResourceProvider, ResourceRef, ResourceSummary,
    StatusLevel,
};
use kube::api::{Api, ListParams};

use crate::inspect;
use crate::provider::{KubeProvider, map_kube_error};

/// Maximum number of objects fetched per list request.
pub const LIST_LIMIT: u32 = 500;

const ROOT_KINDS: &[ResourceKind] = &[ResourceKind::Namespace];
const NAMESPACE_CHILDREN: &[ResourceKind] = &[
    ResourceKind::Pod,
    ResourceKind::Deployment,
    ResourceKind::Service,
];
const NO_KINDS: &[ResourceKind] = &[];

#[async_trait]
impl ResourceProvider for KubeProvider {
    fn root_kinds(&self) -> &[ResourceKind] {
        ROOT_KINDS
    }

    fn child_kinds(&self, parent: &ResourceKind) -> &[ResourceKind] {
        match parent {
            ResourceKind::Namespace => NAMESPACE_CHILDREN,
            _ => NO_KINDS,
        }
    }

    async fn list(
        &self,
        kind: &ResourceKind,
        namespace: Option<&str>,
    ) -> CoreResult<Vec<ResourceSummary>> {
        let now = Utc::now();
        let params = ListParams::default().limit(LIST_LIMIT);

        match kind {
            ResourceKind::Namespace => {
                let api = Api::<Namespace>::all(self.client().clone());
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list namespaces", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|namespace| summarize_namespace(namespace, now))
                    .collect())
            }
            ResourceKind::Pod => {
                let api = Api::<Pod>::namespaced(self.client().clone(), self.scope(namespace));
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list pods", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|pod| summarize_pod(pod, now))
                    .collect())
            }
            ResourceKind::Deployment => {
                let api =
                    Api::<Deployment>::namespaced(self.client().clone(), self.scope(namespace));
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list deployments", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|deployment| summarize_deployment(deployment, now))
                    .collect())
            }
            ResourceKind::Service => {
                let api = Api::<Service>::namespaced(self.client().clone(), self.scope(namespace));
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list services", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|service| summarize_service(service, now))
                    .collect())
            }
            _ => Err(CoreError::Unsupported(
                "resource kind is not supported by the Kubernetes provider",
            )),
        }
    }

    async fn list_all_namespaces(&self, kind: &ResourceKind) -> CoreResult<Vec<ResourceSummary>> {
        let now = Utc::now();
        let params = ListParams::default().limit(LIST_LIMIT);

        match kind {
            ResourceKind::Namespace => {
                let api = Api::<Namespace>::all(self.client().clone());
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list namespaces", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|namespace| summarize_namespace(namespace, now))
                    .collect())
            }
            ResourceKind::Pod => {
                let api = Api::<Pod>::all(self.client().clone());
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list pods", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|pod| summarize_pod(pod, now))
                    .collect())
            }
            ResourceKind::Deployment => {
                let api = Api::<Deployment>::all(self.client().clone());
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list deployments", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|deployment| summarize_deployment(deployment, now))
                    .collect())
            }
            ResourceKind::Service => {
                let api = Api::<Service>::all(self.client().clone());
                let list = api
                    .list(&params)
                    .await
                    .map_err(|err| map_kube_error("failed to list services", err))?;
                Ok(list
                    .items
                    .iter()
                    .map(|service| summarize_service(service, now))
                    .collect())
            }
            _ => Err(CoreError::Unsupported(
                "resource kind is not supported by the Kubernetes provider",
            )),
        }
    }

    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<kestrel_core::ResourceDetail> {
        inspect::inspect(self, reference).await
    }

    fn log_target(&self, reference: &ResourceRef, container: Option<&str>) -> Option<LogTarget> {
        let kind = match reference.kind {
            ResourceKind::Pod => ResourceKind::Pod,
            ResourceKind::Deployment => ResourceKind::Deployment,
            _ => return None,
        };
        let namespace = reference
            .namespace
            .clone()
            .unwrap_or_else(|| self.default_namespace().to_string());
        Some(LogTarget {
            kind: Some(kind),
            namespace: Some(namespace),
            name: reference.name.clone(),
            container: container
                .map(str::trim)
                .filter(|container| !container.is_empty())
                .map(str::to_string),
        })
    }
}

impl KubeProvider {
    /// Namespace to scope namespaced listings to.
    fn scope<'a>(&'a self, namespace: Option<&'a str>) -> &'a str {
        namespace
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty())
            .unwrap_or_else(|| self.default_namespace())
    }
}

/// Maps a pod to a list row.
pub(crate) fn summarize_pod(pod: &Pod, now: DateTime<Utc>) -> ResourceSummary {
    let spec_containers = pod
        .spec
        .as_ref()
        .map(|spec| spec.containers.as_slice())
        .unwrap_or_default();
    let containers: Vec<String> = spec_containers
        .iter()
        .map(|container| container.name.clone())
        .collect();

    let statuses = pod
        .status
        .as_ref()
        .and_then(|status| status.container_statuses.as_deref())
        .unwrap_or_default();
    let waiting_reason = statuses.iter().find_map(|status| {
        status
            .state
            .as_ref()
            .and_then(|state| state.waiting.as_ref())
            .and_then(|waiting| waiting.reason.clone())
    });
    let phase = pod
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref());

    let status_text = waiting_reason
        .clone()
        .or_else(|| phase.map(str::to_string))
        .unwrap_or_else(|| "Unknown".to_string());
    let level = pod_level(waiting_reason.as_deref(), phase);

    let total = containers.len().max(statuses.len());
    let ready = statuses.iter().filter(|status| status.ready).count();
    let restarts: i32 = statuses.iter().map(|status| status.restart_count).sum();
    let detail = (total > 0).then(|| {
        let suffix = if restarts == 1 { "restart" } else { "restarts" };
        format!("{ready}/{total} · {restarts} {suffix}")
    });

    ResourceSummary {
        reference: reference_of(
            pod.metadata.name.as_deref(),
            pod.metadata.namespace.as_deref(),
            ResourceKind::Pod,
        ),
        status: Some(status_text),
        level,
        detail,
        age: humanize_age(pod.metadata.creation_timestamp.as_ref(), now),
        containers,
    }
}

/// Maps a deployment to a list row.
pub(crate) fn summarize_deployment(deployment: &Deployment, now: DateTime<Utc>) -> ResourceSummary {
    let desired = deployment
        .spec
        .as_ref()
        .map(|spec| spec.replicas.unwrap_or(1))
        .unwrap_or(1);
    let status = deployment.status.as_ref();
    let ready = status.and_then(|status| status.ready_replicas).unwrap_or(0);
    let updated = status
        .and_then(|status| status.updated_replicas)
        .unwrap_or(0);
    let available = status
        .and_then(|status| status.available_replicas)
        .unwrap_or(0);

    let level = if desired == 0 || ready >= desired {
        StatusLevel::Ok
    } else if ready > 0 {
        StatusLevel::Warning
    } else {
        StatusLevel::Progressing
    };

    let containers = deployment
        .spec
        .as_ref()
        .map(|spec| &spec.template.spec)
        .and_then(|spec| spec.as_ref())
        .map(|spec| {
            spec.containers
                .iter()
                .map(|container| container.name.clone())
                .collect()
        })
        .unwrap_or_default();

    ResourceSummary {
        reference: reference_of(
            deployment.metadata.name.as_deref(),
            deployment.metadata.namespace.as_deref(),
            ResourceKind::Deployment,
        ),
        status: Some(format!("{ready}/{desired} ready")),
        level,
        detail: Some(format!("{updated} updated · {available} available")),
        age: humanize_age(deployment.metadata.creation_timestamp.as_ref(), now),
        containers,
    }
}

/// Maps a service to a list row.
pub(crate) fn summarize_service(service: &Service, now: DateTime<Utc>) -> ResourceSummary {
    let spec = service.spec.as_ref();
    let service_type = spec
        .and_then(|spec| spec.type_.clone())
        .unwrap_or_else(|| "ClusterIP".to_string());
    let ports = spec
        .and_then(|spec| spec.ports.as_ref())
        .map(|ports| {
            ports
                .iter()
                .map(format_service_port)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|ports| !ports.is_empty());
    let cluster_ip = spec
        .and_then(|spec| spec.cluster_ip.clone())
        .filter(|ip| !ip.is_empty());

    let detail = match (cluster_ip, ports) {
        (Some(ip), Some(ports)) => Some(format!("{ip} · {ports}")),
        (Some(ip), None) => Some(ip),
        (None, Some(ports)) => Some(ports),
        (None, None) => None,
    };

    ResourceSummary {
        reference: reference_of(
            service.metadata.name.as_deref(),
            service.metadata.namespace.as_deref(),
            ResourceKind::Service,
        ),
        status: Some(service_type),
        level: StatusLevel::Ok,
        detail,
        age: humanize_age(service.metadata.creation_timestamp.as_ref(), now),
        containers: Vec::new(),
    }
}

/// Maps a namespace to a list row.
pub(crate) fn summarize_namespace(namespace: &Namespace, now: DateTime<Utc>) -> ResourceSummary {
    let phase = namespace
        .status
        .as_ref()
        .and_then(|status| status.phase.as_deref())
        .unwrap_or("Active");
    let level = match phase {
        "Active" => StatusLevel::Ok,
        "Terminating" => StatusLevel::Progressing,
        _ => StatusLevel::Warning,
    };

    ResourceSummary {
        reference: ResourceRef {
            kind: ResourceKind::Namespace,
            namespace: None,
            name: namespace.metadata.name.clone().unwrap_or_default(),
        },
        status: Some(phase.to_string()),
        level,
        detail: None,
        age: humanize_age(namespace.metadata.creation_timestamp.as_ref(), now),
        containers: Vec::new(),
    }
}

fn reference_of(name: Option<&str>, namespace: Option<&str>, kind: ResourceKind) -> ResourceRef {
    ResourceRef {
        kind,
        namespace: namespace.map(str::to_string),
        name: name.unwrap_or_default().to_string(),
    }
}

fn pod_level(waiting_reason: Option<&str>, phase: Option<&str>) -> StatusLevel {
    if let Some(reason) = waiting_reason {
        return match reason {
            "CrashLoopBackOff"
            | "ErrImagePull"
            | "ImagePullBackOff"
            | "InvalidImageName"
            | "CreateContainerConfigError"
            | "RunContainerError" => StatusLevel::Error,
            _ => StatusLevel::Progressing,
        };
    }
    match phase {
        Some("Running" | "Succeeded") => StatusLevel::Ok,
        Some("Pending") => StatusLevel::Progressing,
        Some("Failed") => StatusLevel::Error,
        _ => StatusLevel::Unknown,
    }
}

fn format_service_port(port: &k8s_openapi::api::core::v1::ServicePort) -> String {
    let protocol = port.protocol.as_deref().unwrap_or("TCP");
    match port.name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => format!("{name} {}/{protocol}", port.port),
        None => format!("{}/{protocol}", port.port),
    }
}

/// Renders a [`LabelSelector`](k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector)
/// as a label query understood by the Kubernetes list API.
pub(crate) fn label_selector(
    selector: &k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector,
) -> Option<String> {
    let mut parts = Vec::new();

    if let Some(labels) = &selector.match_labels {
        for (key, value) in labels {
            parts.push(format!("{key}={value}"));
        }
    }

    if let Some(expressions) = &selector.match_expressions {
        for expression in expressions {
            let key = &expression.key;
            let values = expression.values.as_deref().unwrap_or_default();
            match expression.operator.as_str() {
                "In" if !values.is_empty() => {
                    parts.push(format!("{key} in ({})", values.join(",")));
                }
                "NotIn" if !values.is_empty() => {
                    parts.push(format!("{key} notin ({})", values.join(",")));
                }
                "Exists" => parts.push(key.clone()),
                "DoesNotExist" => parts.push(format!("!{key}")),
                _ => {}
            }
        }
    }

    (!parts.is_empty()).then(|| parts.join(","))
}

/// Formats an object's creation timestamp as a compact age (`45s`, `12m`, `4h`, `2d`, `3y`).
pub(crate) fn humanize_age(created: Option<&Time>, now: DateTime<Utc>) -> Option<String> {
    let created = created?;
    let seconds = (now.timestamp() - created.0.as_second()).max(0);
    Some(humanize_seconds(seconds))
}

/// Formats a duration in seconds the same way `kubectl` renders object age.
pub(crate) fn humanize_seconds(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else if seconds < 31_536_000 {
        format!("{}d", seconds / 86_400)
    } else {
        format!("{}y", seconds / 31_536_000)
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 14, 12, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn sample_pod(running: bool) -> Pod {
        let status = if running {
            r#"{
                "phase": "Running",
                "podIP": "10.244.0.12",
                "containerStatuses": [
                    {"name": "api", "image": "api:1", "imageID": "docker://api", "ready": true, "restartCount": 3, "state": {"running": {"startedAt": "2026-12-12T10:00:00Z"}}},
                    {"name": "sidecar", "image": "envoy:1", "imageID": "docker://envoy", "ready": true, "restartCount": 0, "state": {"running": {"startedAt": "2026-12-12T10:00:00Z"}}}
                ]
            }"#
        } else {
            r#"{
                "phase": "Running",
                "containerStatuses": [
                    {"name": "api", "image": "api:1", "imageID": "docker://api", "ready": false, "restartCount": 7, "state": {"waiting": {"reason": "CrashLoopBackOff", "message": "back-off 5m0s"}}}
                ]
            }"#
        };

        let value = serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "api-0",
                "namespace": "prod",
                "creationTimestamp": "2026-12-12T12:00:00Z"
            },
            "spec": {
                "containers": [
                    {"name": "api", "image": "api:1"},
                    {"name": "sidecar", "image": "envoy:1"}
                ]
            },
            "status": serde_json::from_str::<serde_json::Value>(status).unwrap()
        });
        serde_json::from_value(value).expect("pod fixture")
    }

    #[test]
    fn running_pod_summary() {
        let summary = summarize_pod(&sample_pod(true), now());

        assert_eq!(summary.reference.kind, ResourceKind::Pod);
        assert_eq!(summary.reference.namespace.as_deref(), Some("prod"));
        assert_eq!(summary.reference.name, "api-0");
        assert_eq!(summary.status.as_deref(), Some("Running"));
        assert_eq!(summary.level, StatusLevel::Ok);
        assert_eq!(summary.detail.as_deref(), Some("2/2 · 3 restarts"));
        assert_eq!(summary.age.as_deref(), Some("2d"));
        assert_eq!(summary.containers, vec!["api", "sidecar"]);
    }

    #[test]
    fn crash_loop_pod_summary_is_an_error() {
        let summary = summarize_pod(&sample_pod(false), now());

        assert_eq!(summary.status.as_deref(), Some("CrashLoopBackOff"));
        assert_eq!(summary.level, StatusLevel::Error);
        assert_eq!(summary.detail.as_deref(), Some("0/2 · 7 restarts"));
    }

    #[test]
    fn pending_pod_summary_is_progressing() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "worker-0",
                "namespace": "batch",
                "creationTimestamp": "2026-12-14T11:30:00Z"
            },
            "spec": {"containers": [{"name": "worker", "image": "worker:1"}]},
            "status": {"phase": "Pending"}
        }))
        .expect("pod fixture");

        let summary = summarize_pod(&pod, now());
        assert_eq!(summary.status.as_deref(), Some("Pending"));
        assert_eq!(summary.level, StatusLevel::Progressing);
        assert_eq!(summary.detail.as_deref(), Some("0/1 · 0 restarts"));
        assert_eq!(summary.age.as_deref(), Some("30m"));
    }

    #[test]
    fn deployment_summary_reflects_partial_readiness() {
        let deployment: Deployment = serde_json::from_value(serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {
                "name": "api",
                "namespace": "prod",
                "creationTimestamp": "2026-12-11T12:00:00Z"
            },
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "api"}},
                "template": {
                    "metadata": {"labels": {"app": "api"}},
                    "spec": {"containers": [{"name": "api", "image": "api:1"}, {"name": "sidecar", "image": "envoy:1"}]}
                }
            },
            "status": {"readyReplicas": 2, "updatedReplicas": 3, "availableReplicas": 2}
        }))
        .expect("deployment fixture");

        let summary = summarize_deployment(&deployment, now());
        assert_eq!(summary.reference.kind, ResourceKind::Deployment);
        assert_eq!(summary.status.as_deref(), Some("2/3 ready"));
        assert_eq!(summary.level, StatusLevel::Warning);
        assert_eq!(summary.detail.as_deref(), Some("3 updated · 2 available"));
        assert_eq!(summary.age.as_deref(), Some("3d"));
        assert_eq!(summary.containers, vec!["api", "sidecar"]);
    }

    #[test]
    fn fully_ready_deployment_is_ok() {
        let deployment: Deployment = serde_json::from_value(serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "api", "namespace": "prod"},
            "spec": {
                "replicas": 2,
                "selector": {"matchLabels": {"app": "api"}},
                "template": {"spec": {"containers": [{"name": "api", "image": "api:1"}]}}
            },
            "status": {"readyReplicas": 2, "updatedReplicas": 2, "availableReplicas": 2}
        }))
        .expect("deployment fixture");

        let summary = summarize_deployment(&deployment, now());
        assert_eq!(summary.status.as_deref(), Some("2/2 ready"));
        assert_eq!(summary.level, StatusLevel::Ok);
    }

    #[test]
    fn service_summary_lists_type_ip_and_ports() {
        let service: Service = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {
                "name": "api",
                "namespace": "prod",
                "creationTimestamp": "2026-12-14T11:00:00Z"
            },
            "spec": {
                "type": "ClusterIP",
                "clusterIP": "10.96.0.10",
                "ports": [
                    {"name": "http", "port": 80, "protocol": "TCP", "targetPort": 8080},
                    {"port": 443, "protocol": "TCP"}
                ]
            }
        }))
        .expect("service fixture");

        let summary = summarize_service(&service, now());
        assert_eq!(summary.reference.kind, ResourceKind::Service);
        assert_eq!(summary.status.as_deref(), Some("ClusterIP"));
        assert_eq!(summary.level, StatusLevel::Ok);
        assert_eq!(
            summary.detail.as_deref(),
            Some("10.96.0.10 · http 80/TCP, 443/TCP")
        );
        assert_eq!(summary.age.as_deref(), Some("1h"));
        assert!(summary.containers.is_empty());
    }

    #[test]
    fn namespace_summary_is_active() {
        let namespace: Namespace = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": "prod", "creationTimestamp": "2026-12-14T08:00:00Z"},
            "status": {"phase": "Active"}
        }))
        .expect("namespace fixture");

        let summary = summarize_namespace(&namespace, now());
        assert_eq!(summary.reference.kind, ResourceKind::Namespace);
        assert_eq!(summary.reference.namespace, None);
        assert_eq!(summary.reference.name, "prod");
        assert_eq!(summary.status.as_deref(), Some("Active"));
        assert_eq!(summary.level, StatusLevel::Ok);
        assert_eq!(summary.age.as_deref(), Some("4h"));
    }

    #[test]
    fn humanize_age_uses_compact_units() {
        assert_eq!(humanize_seconds(0), "0s");
        assert_eq!(humanize_seconds(59), "59s");
        assert_eq!(humanize_seconds(60), "1m");
        assert_eq!(humanize_seconds(3_599), "59m");
        assert_eq!(humanize_seconds(3_600), "1h");
        assert_eq!(humanize_seconds(86_399), "23h");
        assert_eq!(humanize_seconds(86_400), "1d");
        assert_eq!(humanize_seconds(31_536_000), "1y");
        assert_eq!(humanize_seconds(-5), "0s");
    }

    #[tokio::test]
    async fn unsupported_kinds_return_error_instead_of_empty_list() {
        let config = kube::Config::new("https://127.0.0.1:65535".parse().expect("valid URI"));
        let client = kube::Client::try_from(config).expect("client");
        let provider = KubeProvider::new(uuid::Uuid::new_v4(), client, "default");
        for label in ["StatefulSet", "DaemonSet", "Event"] {
            let kind = ResourceKind::Other(label.to_string());
            let err = provider
                .list(&kind, None)
                .await
                .expect_err("unsupported kind must not look like an empty list");
            assert!(
                matches!(err, CoreError::Unsupported(_)),
                "{label} list error was {err:?}"
            );
            let err = provider
                .list_all_namespaces(&kind)
                .await
                .expect_err("unsupported kind must not look like an empty list");
            assert!(
                matches!(err, CoreError::Unsupported(_)),
                "{label} all-namespaces error was {err:?}"
            );
        }
    }

    #[test]
    fn all_namespaces_paths_omit_the_namespace_segment() {
        use kube::Resource;

        assert_eq!(Namespace::url_path(&(), None), "/api/v1/namespaces");
        assert_eq!(Pod::url_path(&(), None), "/api/v1/pods");
        assert_eq!(Deployment::url_path(&(), None), "/apis/apps/v1/deployments");
        assert_eq!(Service::url_path(&(), None), "/api/v1/services");

        assert_eq!(
            Pod::url_path(&(), Some("prod")),
            "/api/v1/namespaces/prod/pods"
        );
        assert_eq!(
            Deployment::url_path(&(), Some("prod")),
            "/apis/apps/v1/namespaces/prod/deployments"
        );
    }
}
