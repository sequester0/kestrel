//! YAML manifest and `kubectl describe`-style inspection for Kubernetes resources.

use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{
    Container, ContainerState, ContainerStateTerminated, ContainerStatus, Event, Namespace, Pod,
    Service, ServicePort,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kestrel_core::{CoreError, CoreResult, ResourceDetail, ResourceKind, ResourceRef};
use kube::api::{Api, ListParams};

use crate::provider::{KubeProvider, map_kube_error};
use crate::resources::{humanize_seconds, label_selector};

/// Timestamp type used by the Kubernetes bindings.
type Timestamp = k8s_openapi::jiff::Timestamp;

/// Number of recent events included in a describe output.
const MAX_EVENTS: usize = 10;

/// Fetches the YAML manifest and describe text for `reference`.
pub(crate) async fn inspect(
    provider: &KubeProvider,
    reference: &ResourceRef,
) -> CoreResult<ResourceDetail> {
    let now = Timestamp::now();
    match &reference.kind {
        ResourceKind::Namespace => {
            let mut namespace = Api::<Namespace>::all(provider.client().clone())
                .get(&reference.name)
                .await
                .map_err(|err| map_kube_error("failed to load namespace", err))?;
            let describe = describe_namespace(&namespace);
            namespace.metadata.managed_fields = None;
            Ok(ResourceDetail {
                yaml: to_yaml(&namespace)?,
                describe,
            })
        }
        ResourceKind::Pod => {
            let namespace = scope(provider, reference);
            let mut pod = Api::<Pod>::namespaced(provider.client().clone(), &namespace)
                .get(&reference.name)
                .await
                .map_err(|err| map_kube_error("failed to load pod", err))?;
            let mut describe = describe_pod(&pod);
            describe.push_str(&render_events(
                &recent_events(provider, &namespace, &reference.name, "Pod").await,
                now,
            ));
            pod.metadata.managed_fields = None;
            Ok(ResourceDetail {
                yaml: to_yaml(&pod)?,
                describe,
            })
        }
        ResourceKind::Deployment => {
            let namespace = scope(provider, reference);
            let mut deployment =
                Api::<Deployment>::namespaced(provider.client().clone(), &namespace)
                    .get(&reference.name)
                    .await
                    .map_err(|err| map_kube_error("failed to load deployment", err))?;
            let mut describe = describe_deployment(&deployment);
            describe.push_str(&render_events(
                &recent_events(provider, &namespace, &reference.name, "Deployment").await,
                now,
            ));
            deployment.metadata.managed_fields = None;
            Ok(ResourceDetail {
                yaml: to_yaml(&deployment)?,
                describe,
            })
        }
        ResourceKind::Service => {
            let namespace = scope(provider, reference);
            let mut service = Api::<Service>::namespaced(provider.client().clone(), &namespace)
                .get(&reference.name)
                .await
                .map_err(|err| map_kube_error("failed to load service", err))?;
            let mut describe = describe_service(&service);
            describe.push_str(&render_events(
                &recent_events(provider, &namespace, &reference.name, "Service").await,
                now,
            ));
            service.metadata.managed_fields = None;
            Ok(ResourceDetail {
                yaml: to_yaml(&service)?,
                describe,
            })
        }
        _ => Err(CoreError::Unsupported(
            "inspect is not available for this resource kind",
        )),
    }
}

/// Namespace to look resources up in: the reference namespace, or the connection default.
fn scope(provider: &KubeProvider, reference: &ResourceRef) -> String {
    reference
        .namespace
        .as_deref()
        .map(str::trim)
        .filter(|namespace| !namespace.is_empty())
        .unwrap_or_else(|| provider.default_namespace())
        .to_string()
}

/// Lists the most recent events attached to an object.
///
/// Event access is best-effort: a user may have permission to read the object but not its
/// events, in which case the describe text simply omits them.
async fn recent_events(
    provider: &KubeProvider,
    namespace: &str,
    name: &str,
    kind: &str,
) -> Vec<Event> {
    let selector = format!("involvedObject.name={name},involvedObject.kind={kind}");
    let result = Api::<Event>::namespaced(provider.client().clone(), namespace)
        .list(&ListParams::default().fields(&selector).limit(50))
        .await;

    match result {
        Ok(list) => {
            let mut events = list.items;
            events.sort_by_key(|event| std::cmp::Reverse(event_time(event)));
            events.truncate(MAX_EVENTS);
            events
        }
        Err(err) => {
            tracing::debug!(error = %err, "failed to list Kubernetes events");
            Vec::new()
        }
    }
}

fn event_time(event: &Event) -> Option<Timestamp> {
    event
        .last_timestamp
        .as_ref()
        .map(|time| time.0)
        .or_else(|| event.event_time.as_ref().map(|time| time.0))
        .or_else(|| event.first_timestamp.as_ref().map(|time| time.0))
        .or_else(|| {
            event
                .metadata
                .creation_timestamp
                .as_ref()
                .map(|time| time.0)
        })
}

fn render_events(events: &[Event], now: Timestamp) -> String {
    if events.is_empty() {
        return "Events:       <none>\n".to_string();
    }

    let mut out = String::from(
        "Events:\n  Type     Reason               Age   From                 Message\n  ----     ------               ----  ----                 -------\n",
    );
    for event in events {
        let kind = event.type_.as_deref().unwrap_or("Normal");
        let reason = event.reason.as_deref().unwrap_or("<none>");
        let age = event_time(event)
            .map(|time| humanize_seconds(now.as_second() - time.as_second()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let from = event
            .reporting_component
            .as_deref()
            .or_else(|| {
                event
                    .source
                    .as_ref()
                    .and_then(|source| source.component.as_deref())
            })
            .unwrap_or_default();
        let message = event.message.as_deref().unwrap_or("").replace('\n', " ");
        out.push_str(&format!(
            "  {kind:<8} {reason:<20} {age:<5} {from:<20} {message}\n"
        ));
    }
    out
}

fn describe_namespace(namespace: &Namespace) -> String {
    let mut out = String::new();
    push_metadata(&mut out, &namespace.metadata, "Created");

    let status = namespace.status.as_ref();
    field(
        &mut out,
        "Status",
        status
            .and_then(|status| status.phase.as_deref())
            .unwrap_or("Active"),
    );
    push_conditions(
        &mut out,
        status
            .and_then(|status| status.conditions.as_ref())
            .map(|conditions| {
                conditions
                    .iter()
                    .map(|condition| {
                        (
                            condition.type_.clone(),
                            condition.status.clone(),
                            condition.reason.clone().unwrap_or_default(),
                            condition.message.clone().unwrap_or_default(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
    );
    out
}

fn describe_pod(pod: &Pod) -> String {
    let mut out = String::new();
    push_metadata(&mut out, &pod.metadata, "Created");

    let spec = pod.spec.as_ref();
    let status = pod.status.as_ref();
    field(
        &mut out,
        "Status",
        status
            .and_then(|status| status.phase.as_deref())
            .unwrap_or("Unknown"),
    );
    if let Some(node) = spec
        .and_then(|spec| spec.node_name.as_deref())
        .filter(|node| !node.is_empty())
    {
        field(&mut out, "Node", node);
    }
    if let Some(ip) = status
        .and_then(|status| status.pod_ip.as_deref())
        .filter(|ip| !ip.is_empty())
    {
        field(&mut out, "IP", ip);
    }
    if let Some(qos) = status.and_then(|status| status.qos_class.as_deref()) {
        field(&mut out, "QoS Class", qos);
    }

    let containers = spec
        .map(|spec| spec.containers.as_slice())
        .unwrap_or_default();
    if !containers.is_empty() {
        out.push_str("Containers:\n");
        let statuses = status
            .and_then(|status| status.container_statuses.as_deref())
            .unwrap_or_default();
        for container in containers {
            let container_status = statuses
                .iter()
                .find(|container_status| container_status.name == container.name);
            push_container(&mut out, container, container_status);
        }
    }

    push_conditions(
        &mut out,
        status
            .and_then(|status| status.conditions.as_ref())
            .map(|conditions| {
                conditions
                    .iter()
                    .map(|condition| {
                        (
                            condition.type_.clone(),
                            condition.status.clone(),
                            condition.reason.clone().unwrap_or_default(),
                            condition.message.clone().unwrap_or_default(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
    );
    out
}

fn describe_deployment(deployment: &Deployment) -> String {
    let mut out = String::new();
    push_metadata(&mut out, &deployment.metadata, "Created");

    let spec = deployment.spec.as_ref();
    let status = deployment.status.as_ref();
    let desired = spec.map(|spec| spec.replicas.unwrap_or(1)).unwrap_or(1);
    let total = status.and_then(|status| status.replicas).unwrap_or(0);
    let ready = status.and_then(|status| status.ready_replicas).unwrap_or(0);
    let updated = status
        .and_then(|status| status.updated_replicas)
        .unwrap_or(0);
    let available = status
        .and_then(|status| status.available_replicas)
        .unwrap_or(0);
    let unavailable = status
        .and_then(|status| status.unavailable_replicas)
        .unwrap_or(0);

    field(
        &mut out,
        "Replicas",
        format!(
            "{desired} desired | {updated} updated | {total} total | {ready} ready | {available} available | {unavailable} unavailable"
        ),
    );
    if let Some(selector) = spec.map(|spec| &spec.selector).and_then(label_selector) {
        field(&mut out, "Selector", selector);
    }
    if let Some(strategy) = spec
        .and_then(|spec| spec.strategy.as_ref())
        .and_then(|strategy| strategy.type_.as_deref())
    {
        field(&mut out, "Strategy", strategy);
    }

    let containers = spec
        .map(|spec| &spec.template.spec)
        .and_then(|spec| spec.as_ref())
        .map(|spec| spec.containers.as_slice())
        .unwrap_or_default();
    if !containers.is_empty() {
        out.push_str("Containers:\n");
        for container in containers {
            push_container(&mut out, container, None);
        }
    }

    push_conditions(
        &mut out,
        status
            .and_then(|status| status.conditions.as_ref())
            .map(|conditions| {
                conditions
                    .iter()
                    .map(|condition| {
                        (
                            condition.type_.clone(),
                            condition.status.clone(),
                            condition.reason.clone().unwrap_or_default(),
                            condition.message.clone().unwrap_or_default(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
    );
    out
}

fn describe_service(service: &Service) -> String {
    let mut out = String::new();
    push_metadata(&mut out, &service.metadata, "Created");

    let spec = service.spec.as_ref();
    field(
        &mut out,
        "Type",
        spec.and_then(|spec| spec.type_.clone())
            .unwrap_or_else(|| "ClusterIP".to_string()),
    );
    if let Some(cluster_ip) = spec
        .and_then(|spec| spec.cluster_ip.as_deref())
        .filter(|ip| !ip.is_empty())
    {
        field(&mut out, "ClusterIP", cluster_ip);
    }
    let ports: Vec<String> = spec
        .and_then(|spec| spec.ports.as_ref())
        .map(|ports| ports.iter().map(describe_service_port).collect())
        .unwrap_or_default();
    if !ports.is_empty() {
        field(&mut out, "Ports", ports.join(", "));
    }
    if let Some(selector) = spec.and_then(|spec| spec.selector.as_ref()) {
        let rendered = selector
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(",");
        if !rendered.is_empty() {
            field(&mut out, "Selector", rendered);
        }
    }
    out
}

fn describe_service_port(port: &ServicePort) -> String {
    let protocol = port.protocol.as_deref().unwrap_or("TCP");
    match port.name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => format!("{name} {}/{protocol}", port.port),
        None => format!("{}/{protocol}", port.port),
    }
}

fn push_metadata(out: &mut String, metadata: &ObjectMeta, created_label: &str) {
    field(out, "Name", metadata.name.as_deref().unwrap_or("<unknown>"));
    if let Some(namespace) = metadata
        .namespace
        .as_deref()
        .filter(|namespace| !namespace.is_empty())
    {
        field(out, "Namespace", namespace);
    }
    if let Some(labels) = metadata.labels.as_ref().filter(|labels| !labels.is_empty()) {
        let rendered = labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(",");
        field(out, "Labels", rendered);
    }
    if let Some(created) = metadata.creation_timestamp.as_ref() {
        field(out, created_label, created.0);
    }
}

fn push_container(out: &mut String, container: &Container, status: Option<&ContainerStatus>) {
    out.push_str(&format!("  {}:\n", container.name));
    nested_field(out, "Image", container.image.as_deref().unwrap_or("<none>"));
    if let Some(status) = status {
        nested_field(out, "Ready", status.ready);
        nested_field(out, "Restart Count", status.restart_count);
        nested_field(out, "State", container_state(status.state.as_ref()));
        if let Some(last_state) = status.last_state.as_ref()
            && container_state_present(last_state)
        {
            nested_field(out, "Last State", container_state(Some(last_state)));
        }
    }
}

fn container_state_present(state: &ContainerState) -> bool {
    state.waiting.is_some() || state.running.is_some() || state.terminated.is_some()
}

fn container_state(state: Option<&ContainerState>) -> String {
    let Some(state) = state else {
        return "Unknown".to_string();
    };
    if let Some(waiting) = state.waiting.as_ref() {
        return match waiting
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
        {
            Some(reason) => format!("Waiting ({reason})"),
            None => "Waiting".to_string(),
        };
    }
    if state.running.is_some() {
        return "Running".to_string();
    }
    if let Some(terminated) = state.terminated.as_ref() {
        return terminated_state(terminated);
    }
    "Unknown".to_string()
}

fn terminated_state(terminated: &ContainerStateTerminated) -> String {
    let mut details = Vec::new();
    if let Some(reason) = terminated
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
    {
        details.push(reason.to_string());
    }
    details.push(format!("exit {}", terminated.exit_code));
    if let Some(finished_at) = terminated.finished_at.as_ref() {
        details.push(format!("finished {}", finished_at.0));
    }
    format!("Terminated ({})", details.join(", "))
}

fn push_conditions(out: &mut String, conditions: Vec<(String, String, String, String)>) {
    if conditions.is_empty() {
        return;
    }
    out.push_str("Conditions:\n");
    out.push_str(&format!(
        "  {:<20} {:<8} {:<22} {}\n",
        "Type", "Status", "Reason", "Message"
    ));
    for (kind, status, reason, message) in conditions {
        out.push_str(&format!(
            "  {kind:<20} {status:<8} {reason:<22} {message}\n"
        ));
    }
}

fn field(out: &mut String, label: &str, value: impl std::fmt::Display) {
    out.push_str(&format!("{:<14}{}\n", format!("{label}:"), value));
}

fn nested_field(out: &mut String, label: &str, value: impl std::fmt::Display) {
    out.push_str(&format!("    {:<15}{}\n", format!("{label}:"), value));
}

fn to_yaml<T: serde::Serialize>(object: &T) -> CoreResult<String> {
    serde_yaml_ng::to_string(object)
        .map_err(|err| CoreError::Internal(format!("failed to render YAML: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> Timestamp {
        "2026-12-14T12:00:00Z".parse().expect("valid timestamp")
    }

    #[test]
    fn pod_describe_has_status_containers_and_conditions() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "api-0",
                "namespace": "prod",
                "labels": {"app": "api"},
                "creationTimestamp": "2026-12-12T12:00:00Z"
            },
            "spec": {
                "nodeName": "node-1",
                "containers": [{"name": "api", "image": "api:1"}]
            },
            "status": {
                "phase": "Running",
                "podIP": "10.244.0.12",
                "containerStatuses": [{
                    "name": "api", "image": "api:1", "imageID": "docker://api",
                    "ready": true, "restartCount": 3,
                    "state": {"waiting": {"reason": "CrashLoopBackOff"}}
                }],
                "conditions": [{
                    "type": "Ready", "status": "False",
                    "reason": "ContainersNotReady", "message": "containers with unready status: [api]"
                }]
            }
        }))
        .expect("pod fixture");

        let describe = describe_pod(&pod);
        assert!(describe.contains("Name:         api-0"));
        assert!(describe.contains("Namespace:    prod"));
        assert!(describe.contains("Labels:       app=api"));
        assert!(describe.contains("Status:       Running"));
        assert!(describe.contains("Node:         node-1"));
        assert!(describe.contains("Containers:"));
        assert!(describe.contains("Restart Count: 3"));
        assert!(describe.contains("Waiting (CrashLoopBackOff)"));
        assert!(describe.contains("Conditions:"));
        assert!(describe.contains("ContainersNotReady"));
    }

    #[test]
    fn pod_describe_reports_terminated_state_and_oomkilled_last_state() {
        let pod: Pod = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "worker-0",
                "namespace": "prod"
            },
            "spec": {
                "containers": [{"name": "worker", "image": "worker:1"}]
            },
            "status": {
                "phase": "Running",
                "containerStatuses": [{
                    "name": "worker",
                    "image": "worker:1",
                    "imageID": "docker://worker",
                    "ready": true,
                    "restartCount": 5,
                    "state": {
                        "terminated": {
                            "reason": "Error",
                            "exitCode": 1,
                            "finishedAt": "2026-12-14T11:55:00Z"
                        }
                    },
                    "lastState": {
                        "terminated": {
                            "reason": "OOMKilled",
                            "exitCode": 137,
                            "finishedAt": "2026-12-14T11:50:00Z"
                        }
                    }
                }]
            }
        }))
        .expect("pod fixture");

        let describe = describe_pod(&pod);
        assert!(describe.contains("Restart Count: 5"));
        assert!(
            describe.contains(
                "State:         Terminated (Error, exit 1, finished 2026-12-14T11:55:00Z)"
            )
        );
        assert!(describe.contains(
            "Last State:    Terminated (OOMKilled, exit 137, finished 2026-12-14T11:50:00Z)"
        ));
    }

    #[test]
    fn deployment_describe_reports_replica_counts() {
        let deployment: Deployment = serde_json::from_value(serde_json::json!({
            "apiVersion": "apps/v1",
            "kind": "Deployment",
            "metadata": {"name": "api", "namespace": "prod"},
            "spec": {
                "replicas": 3,
                "selector": {"matchLabels": {"app": "api"}},
                "strategy": {"type": "RollingUpdate"},
                "template": {"spec": {"containers": [{"name": "api", "image": "api:1"}]}}
            },
            "status": {"replicas": 3, "readyReplicas": 2, "updatedReplicas": 3, "availableReplicas": 2, "unavailableReplicas": 1}
        }))
        .expect("deployment fixture");

        let describe = describe_deployment(&deployment);
        assert!(
            describe.contains(
                "3 desired | 3 updated | 3 total | 2 ready | 2 available | 1 unavailable"
            )
        );
        assert!(describe.contains("Selector:     app=api"));
        assert!(describe.contains("Strategy:     RollingUpdate"));
    }

    #[test]
    fn service_describe_lists_ports() {
        let service: Service = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Service",
            "metadata": {"name": "api", "namespace": "prod"},
            "spec": {
                "type": "ClusterIP",
                "clusterIP": "10.96.0.10",
                "selector": {"app": "api"},
                "ports": [{"name": "http", "port": 80, "protocol": "TCP", "targetPort": 8080}]
            }
        }))
        .expect("service fixture");

        let describe = describe_service(&service);
        assert!(describe.contains("Type:         ClusterIP"));
        assert!(describe.contains("ClusterIP:    10.96.0.10"));
        assert!(describe.contains("Ports:        http 80/TCP"));
        assert!(describe.contains("Selector:     app=api"));
    }

    #[test]
    fn events_render_with_age_and_message() {
        let event: Event = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Event",
            "metadata": {"name": "api-0.123", "namespace": "prod"},
            "type": "Warning",
            "reason": "BackOff",
            "message": "Back-off restarting failed container",
            "reportingComponent": "kubelet",
            "lastTimestamp": "2026-12-14T11:56:00Z",
            "involvedObject": {"name": "api-0", "kind": "Pod"}
        }))
        .expect("event fixture");

        let rendered = render_events(&[event], now());
        assert!(rendered.contains("Events:"));
        assert!(rendered.contains("Warning"));
        assert!(rendered.contains("BackOff"));
        assert!(rendered.contains("4m"));
        assert!(rendered.contains("Back-off restarting failed container"));
    }

    #[test]
    fn no_events_renders_none() {
        assert_eq!(render_events(&[], now()), "Events:       <none>\n");
    }

    #[test]
    fn yaml_output_strips_managed_fields() {
        let mut pod: Pod = serde_json::from_value(serde_json::json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {
                "name": "api-0",
                "namespace": "prod",
                "managedFields": [{"manager": "kubectl", "operation": "Update"}]
            },
            "spec": {"containers": [{"name": "api", "image": "api:1"}]}
        }))
        .expect("pod fixture");
        pod.metadata.managed_fields = None;

        let yaml = to_yaml(&pod).expect("yaml");
        assert!(!yaml.contains("managedFields"));
        assert!(yaml.contains("name: api-0"));
    }
}
