//! [`LogStreamProvider`] implementation: pod logs, and merged logs for deployments.

use async_trait::async_trait;
use futures_util::{AsyncBufReadExt, StreamExt};
use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::Pod;
use kestrel_core::{
    CancellationToken, CoreError, CoreResult, LogLine, LogRequest, LogStreamProvider, LogTarget,
    ResourceKind,
};
use kube::api::{Api, ListParams, LogParams};
use tokio::sync::mpsc;

use crate::provider::{KubeProvider, map_kube_error};
use crate::resources::label_selector;

/// Capacity of the bounded line channel; the UI drains it faster than pods emit.
pub const LOG_CHANNEL_CAPACITY: usize = 1024;

#[async_trait]
impl LogStreamProvider for KubeProvider {
    async fn stream_logs(
        &self,
        request: LogRequest,
    ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>> {
        let LogRequest {
            target,
            follow,
            tail_lines,
            previous,
            cancel,
        } = request;
        let (sender, receiver) = mpsc::channel(LOG_CHANNEL_CAPACITY);
        let namespace = target
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty())
            .unwrap_or_else(|| self.default_namespace())
            .to_string();
        let client = self.client().clone();

        match target.kind {
            None | Some(ResourceKind::Pod) => {
                let containers = pod_containers(&client, &namespace, &target).await?;
                let merged = containers.len() > 1;
                for container in containers {
                    let source = if merged {
                        format!("{}/{container}", target.name)
                    } else {
                        container.clone()
                    };
                    spawn_stream(StreamRequest {
                        sender: sender.clone(),
                        client: client.clone(),
                        namespace: namespace.clone(),
                        pod: target.name.clone(),
                        container,
                        source,
                        follow,
                        tail_lines,
                        previous,
                        cancel: cancel.clone(),
                    });
                }
            }
            Some(ResourceKind::Deployment) => {
                let deployment = Api::<Deployment>::namespaced(client.clone(), &namespace)
                    .get(&target.name)
                    .await
                    .map_err(|err| map_kube_error("failed to load deployment", err))?;
                let selector = deployment_selector(&deployment).ok_or(CoreError::Unsupported(
                    "deployment has no label selector to find pods",
                ))?;
                let pods = Api::<Pod>::namespaced(client.clone(), &namespace)
                    .list(&ListParams::default().labels(&selector))
                    .await
                    .map_err(|err| map_kube_error("failed to list deployment pods", err))?;

                for pod in pods.items {
                    let Some(pod_name) = pod.metadata.name.clone() else {
                        continue;
                    };
                    for container in container_names(&pod, target.container.as_deref()) {
                        spawn_stream(StreamRequest {
                            sender: sender.clone(),
                            client: client.clone(),
                            namespace: namespace.clone(),
                            pod: pod_name.clone(),
                            source: format!("{pod_name}/{container}"),
                            container,
                            follow,
                            tail_lines,
                            previous,
                            cancel: cancel.clone(),
                        });
                    }
                }
            }
            Some(_) => {
                return Err(CoreError::Unsupported(
                    "logs are only available for pods and deployments",
                ));
            }
        }

        // The returned receiver closes once every spawned task drops its sender.
        drop(sender);
        Ok(receiver)
    }
}

struct StreamRequest {
    sender: mpsc::Sender<CoreResult<LogLine>>,
    client: kube::Client,
    namespace: String,
    pod: String,
    container: String,
    source: String,
    follow: bool,
    tail_lines: Option<usize>,
    previous: bool,
    cancel: CancellationToken,
}

fn spawn_stream(request: StreamRequest) {
    tokio::spawn(async move {
        let StreamRequest {
            sender,
            client,
            namespace,
            pod,
            container,
            source,
            follow,
            tail_lines,
            previous,
            cancel,
        } = request;

        let api = Api::<Pod>::namespaced(client, &namespace);
        let params = log_params(&container, follow, tail_lines, previous);

        // Opening a stream can block on a slow API server; a closed tab must not wait for the
        // request to finish before the task goes away.
        let stream = tokio::select! {
            _ = cancel.cancelled() => return,
            stream = api.log_stream(&pod, &params) => stream,
        };

        let stream = match stream {
            Ok(stream) => stream,
            Err(err) => {
                let _ = sender
                    .send(Err(map_kube_error("failed to open log stream", err)))
                    .await;
                return;
            }
        };

        let mut lines = stream.lines();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                next = lines.next() => match next {
                    None => break,
                    Some(Ok(raw)) => {
                        if sender.send(Ok(parse_log_line(raw, &source))).await.is_err() {
                            break;
                        }
                    }
                    Some(Err(err)) => {
                        let _ = sender
                            .send(Err(CoreError::Connection(format!("log stream error: {err}"))))
                            .await;
                        break;
                    }
                },
            }
        }
    });
}

/// Builds the pod log query parameters, including `previous` for restarted containers.
pub(crate) fn log_params(
    container: &str,
    follow: bool,
    tail_lines: Option<usize>,
    previous: bool,
) -> LogParams {
    LogParams {
        container: Some(container.to_string()),
        follow,
        tail_lines: tail_lines.map(|lines| lines as i64),
        previous,
        timestamps: true,
        ..LogParams::default()
    }
}

/// Container names to stream for a pod target.
async fn pod_containers(
    client: &kube::Client,
    namespace: &str,
    target: &LogTarget,
) -> CoreResult<Vec<String>> {
    if let Some(container) = target
        .container
        .as_deref()
        .map(str::trim)
        .filter(|container| !container.is_empty())
    {
        return Ok(vec![container.to_string()]);
    }

    let pod = Api::<Pod>::namespaced(client.clone(), namespace)
        .get(&target.name)
        .await
        .map_err(|err| map_kube_error("failed to load pod", err))?;
    let containers = container_names(&pod, None);
    if containers.is_empty() {
        return Err(CoreError::Unsupported("pod declares no containers"));
    }
    Ok(containers)
}

/// Container names of `pod`, narrowed to `requested` when it is set.
fn container_names(pod: &Pod, requested: Option<&str>) -> Vec<String> {
    if let Some(container) = requested
        .map(str::trim)
        .filter(|container| !container.is_empty())
    {
        return vec![container.to_string()];
    }

    pod.spec
        .as_ref()
        .map(|spec| {
            spec.containers
                .iter()
                .map(|container| container.name.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Renders a [`LabelSelector`] as a `key=value` query for the list API.
fn deployment_selector(deployment: &Deployment) -> Option<String> {
    deployment
        .spec
        .as_ref()
        .map(|spec| &spec.selector)
        .and_then(label_selector)
}

/// Splits the leading RFC3339 timestamp that `timestamps: true` adds to each line.
pub(crate) fn parse_log_line(raw: String, source: &str) -> LogLine {
    let mut line = LogLine {
        timestamp: None,
        source: Some(source.to_string()),
        message: raw.clone(),
        is_stderr: false,
    };

    if let Some((timestamp, message)) = raw.split_once(' ')
        && chrono::DateTime::parse_from_rfc3339(timestamp).is_ok()
    {
        line.timestamp = Some(timestamp.to_string());
        line.message = message.to_string();
    }

    line
}

#[cfg(test)]
mod tests {
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;

    use super::*;

    #[test]
    fn splits_rfc3339_timestamp_from_the_message() {
        let line = parse_log_line(
            "2026-12-14T09:15:01.123456789Z INFO starting worker".to_string(),
            "api",
        );

        assert_eq!(
            line.timestamp.as_deref(),
            Some("2026-12-14T09:15:01.123456789Z")
        );
        assert_eq!(line.message, "INFO starting worker");
        assert_eq!(line.source.as_deref(), Some("api"));
        assert!(!line.is_stderr);
    }

    #[test]
    fn keeps_the_full_line_when_the_prefix_is_not_a_timestamp() {
        let line = parse_log_line("plain log message".to_string(), "api");

        assert_eq!(line.timestamp, None);
        assert_eq!(line.message, "plain log message");
        assert_eq!(line.source.as_deref(), Some("api"));
    }

    #[test]
    fn keeps_messages_that_contain_spaces_and_colons() {
        let line = parse_log_line(
            "2026-12-14T09:15:01Z 2026-12-14 09:15:01,000 ERROR db: timeout".to_string(),
            "worker",
        );

        assert_eq!(line.timestamp.as_deref(), Some("2026-12-14T09:15:01Z"));
        assert_eq!(line.message, "2026-12-14 09:15:01,000 ERROR db: timeout");
    }

    #[test]
    fn invalid_timestamp_prefix_is_kept_verbatim() {
        let line = parse_log_line(
            "2026-13-40T99:99:99Z not really a timestamp".to_string(),
            "api",
        );

        assert_eq!(line.timestamp, None);
        assert_eq!(line.message, "2026-13-40T99:99:99Z not really a timestamp");
    }

    #[test]
    fn empty_message_after_timestamp_is_preserved() {
        let line = parse_log_line("2026-12-14T09:15:01Z ".to_string(), "api");

        assert_eq!(line.timestamp.as_deref(), Some("2026-12-14T09:15:01Z"));
        assert_eq!(line.message, "");
    }

    #[test]
    fn label_selector_renders_match_labels_and_expressions() {
        let selector: LabelSelector = serde_json::from_value(serde_json::json!({
            "matchLabels": {"app": "api", "tier": "backend"},
            "matchExpressions": [
                {"key": "env", "operator": "In", "values": ["prod", "staging"]},
                {"key": "canary", "operator": "DoesNotExist"}
            ]
        }))
        .expect("selector fixture");

        let rendered = label_selector(&selector).expect("selector");
        assert_eq!(
            rendered,
            "app=api,tier=backend,env in (prod,staging),!canary"
        );
    }

    #[test]
    fn empty_selector_renders_nothing() {
        let selector = LabelSelector {
            match_labels: None,
            match_expressions: None,
        };
        assert_eq!(label_selector(&selector), None);
    }

    #[test]
    fn previous_log_request_builds_previous_query_parameter() {
        use kube::Resource;
        use kube::api::Request;

        let params = log_params("api", true, Some(100), true);
        assert!(params.previous);
        let path = Pod::url_path(&(), Some("prod"));
        let request = Request::new(path)
            .logs("api-0", &params)
            .expect("log request");
        let query = request.uri().query().expect("query string");
        assert!(query.contains("previous=true"), "query was {query}");
        assert!(query.contains("container=api"), "query was {query}");
        assert!(query.contains("follow=true"), "query was {query}");
        assert!(query.contains("tailLines=100"), "query was {query}");
        assert!(query.contains("timestamps=true"), "query was {query}");

        let current = log_params("api", false, None, false);
        assert!(!current.previous);
        let request = Request::new(Pod::url_path(&(), Some("prod")))
            .logs("api-0", &current)
            .expect("log request");
        let query = request.uri().query().unwrap_or_default();
        assert!(!query.contains("previous"), "query was {query}");
    }
}
