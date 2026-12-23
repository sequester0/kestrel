//! Kubernetes resource discovery, describe-only inspection and log tailing.

use std::sync::Arc;

use kestrel_core::{
    ApprovalKind, CoreError, LogRequest, ResourceDetail, ResourceKind, ResourceRef,
    ResourceSummary, StatusLevel,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::tools::{
    ToolError, ToolOutput, ToolRunState, capped_redacted_tail_text, capped_redacted_text,
    log_collect_timeout, optional_bool, optional_string, optional_u64, render_streamed_logs,
    require_approval, required_string, resolve_scoped, stream_log_lines,
};

fn map_kind(input: Option<&str>) -> Result<ResourceKind, ToolError> {
    let raw = input.unwrap_or("pods").trim().to_ascii_lowercase();
    match raw.as_str() {
        "pods" | "pod" | "po" => Ok(ResourceKind::Pod),
        "deployments" | "deployment" | "deploy" => Ok(ResourceKind::Deployment),
        "services" | "service" | "svc" => Ok(ResourceKind::Service),
        "namespaces" | "namespace" | "ns" => Ok(ResourceKind::Namespace),
        other => Err(ToolError::Failed(format!(
            "unsupported Kubernetes resource kind `{other}`; use pods, deployments, services or \
             namespaces"
        ))),
    }
}

fn is_permission_denied_error(err: &CoreError) -> bool {
    match err {
        CoreError::Auth(_) => true,
        other => {
            let message = other.to_string().to_ascii_lowercase();
            message.contains("forbidden")
                || message.contains("permission")
                || message.contains("unauthorized")
                || message.contains("not authorized")
                || message.contains("access denied")
                || message.contains("403")
        }
    }
}

fn kind_label(kind: &ResourceKind) -> String {
    match kind {
        ResourceKind::Namespace => "Namespace".to_string(),
        ResourceKind::Pod => "Pod".to_string(),
        ResourceKind::Deployment => "Deployment".to_string(),
        ResourceKind::Service => "Service".to_string(),
        ResourceKind::Other(label) => label.clone(),
        _ => "Resource".to_string(),
    }
}

fn plural_label(kind: &ResourceKind) -> String {
    match kind {
        ResourceKind::Namespace => "Namespaces".to_string(),
        ResourceKind::Pod => "Pods".to_string(),
        ResourceKind::Deployment => "Deployments".to_string(),
        ResourceKind::Service => "Services".to_string(),
        ResourceKind::Other(label) => format!("{label}s"),
        _ => "Resources".to_string(),
    }
}

fn restart_count(detail: &str) -> u64 {
    let lower = detail.to_ascii_lowercase();
    let Some(position) = lower.find("restart") else {
        return 0;
    };
    let prefix = &detail[..position];
    let mut digits_rev = String::new();
    let mut started = false;
    for ch in prefix.chars().rev() {
        if ch.is_ascii_digit() {
            digits_rev.push(ch);
            started = true;
        } else if started {
            break;
        } else if ch.is_whitespace() {
            continue;
        } else {
            break;
        }
    }
    digits_rev
        .chars()
        .rev()
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

fn summary_is_unhealthy(summary: &ResourceSummary) -> bool {
    if matches!(summary.level, StatusLevel::Warning | StatusLevel::Error) {
        return true;
    }
    if summary
        .detail
        .as_deref()
        .is_some_and(|detail| restart_count(detail) > 0)
    {
        return true;
    }
    if let Some(status) = summary.status.as_deref() {
        let lower = status.to_ascii_lowercase();
        if lower.contains("crashloop")
            || lower.contains("oom")
            || lower.contains("error")
            || lower.contains("fail")
            || lower.contains("backoff")
            || lower.starts_with("0/")
        {
            return true;
        }
        if summary.reference.kind == ResourceKind::Pod
            && !matches!(lower.as_str(), "running" | "succeeded" | "completed")
        {
            return true;
        }
    }
    false
}

pub(crate) async fn find(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let requested_kind = optional_string(args, "kind")?;
    let kind = map_kind(requested_kind.as_deref())?;
    let name_filter = optional_string(args, "name")?.map(|name| name.to_lowercase());
    let unhealthy_only = optional_bool(args, "unhealthy")?.unwrap_or(false);
    let provider = state
        .sessions
        .resource_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;

    let mut fallback_note: Option<&'static str> = None;
    let resources = match provider.list_all_namespaces(&kind).await {
        Ok(resources) => resources,
        Err(CoreError::Unsupported(_)) => {
            fallback_note =
                Some("cluster-wide listing is not supported; used the default namespace");
            provider
                .list(&kind, None)
                .await
                .map_err(|err| ToolError::from_core(err, cancel))?
        }
        Err(err) if is_permission_denied_error(&err) => {
            fallback_note =
                Some("cluster-wide listing was not permitted; used the default namespace");
            provider
                .list(&kind, None)
                .await
                .map_err(|err| ToolError::from_core(err, cancel))?
        }
        Err(err) => return Err(ToolError::from_core(err, cancel)),
    };

    let total_before_filters = resources.len();
    let mut rows = Vec::new();
    for summary in resources {
        if let Some(filter) = name_filter.as_deref()
            && !summary.reference.name.to_lowercase().contains(filter)
        {
            continue;
        }
        if unhealthy_only && !summary_is_unhealthy(&summary) {
            continue;
        }
        let namespace = summary
            .reference
            .namespace
            .as_deref()
            .filter(|namespace| !namespace.trim().is_empty())
            .unwrap_or("-");
        let status = summary
            .status
            .as_deref()
            .filter(|status| !status.trim().is_empty())
            .unwrap_or("-");
        let detail = summary
            .detail
            .as_deref()
            .filter(|detail| !detail.trim().is_empty())
            .unwrap_or("-");
        let age = summary
            .age
            .as_deref()
            .filter(|age| !age.trim().is_empty())
            .unwrap_or("-");
        let container_note = if summary.containers.is_empty() {
            String::new()
        } else {
            format!(" containers={}", summary.containers.join(","))
        };
        rows.push(format!(
            "{} | {} | {} | {} | {}{} | {}",
            namespace,
            kind_label(&summary.reference.kind),
            summary.reference.name,
            status,
            detail,
            container_note,
            age
        ));
    }
    rows.sort();
    let total = rows.len();
    rows.truncate(100);
    let mut body = String::new();
    if let Some(note) = fallback_note {
        body.push_str(&format!("note: {note}\n"));
    }
    if rows.is_empty() {
        body.push_str(&format!(
            "(no matching {}; {} inspected)",
            plural_label(&kind).to_lowercase(),
            total_before_filters
        ));
    } else {
        body.push_str("namespace | kind | name | status | detail | age\n");
        body.push_str(&rows.join("\n"));
        if total > rows.len() {
            body.push_str(&format!(
                "\n… {} more resources omitted",
                total - rows.len()
            ));
        }
    }
    let title = match name_filter.as_deref() {
        Some(filter) => format!(
            "Kubernetes {} matching `{}` on {}",
            plural_label(&kind).to_lowercase(),
            filter,
            scoped.alias
        ),
        None => format!(
            "Kubernetes {} on {}",
            plural_label(&kind).to_lowercase(),
            scoped.alias
        ),
    };
    Ok(ToolOutput {
        title,
        body: crate::redact::redact_secrets(&body),
        truncated: total > rows.len(),
        connection: Some(scoped.profile.id),
        proposal: None,
    })
}

pub(crate) async fn describe(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let kind_arg = required_string(args, "kind")?;
    let kind = map_kind(Some(&kind_arg))?;
    let name = required_string(args, "name")?;
    let namespace = optional_string(args, "namespace")?;
    let reference = ResourceRef {
        kind,
        namespace: namespace.clone(),
        name: name.clone(),
    };
    let provider = state
        .sessions
        .resource_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let ResourceDetail { describe, .. } = provider
        .inspect(&reference)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let title = format!(
        "Describe {} {}{} on {}",
        kind_label(&reference.kind),
        namespace
            .as_deref()
            .map(|namespace| format!("{namespace}/"))
            .unwrap_or_default(),
        name,
        scoped.alias
    );
    Ok(capped_redacted_text(
        title,
        describe,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

pub(crate) async fn logs(
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let kind_arg = required_string(args, "kind")?;
    let kind = map_kind(Some(&kind_arg))?;
    let name = required_string(args, "name")?;
    let namespace = optional_string(args, "namespace")?;
    let container = optional_string(args, "container")?;
    let tail = optional_u64(args, "tail")?.unwrap_or(200).clamp(1, 200) as usize;
    let previous = optional_bool(args, "previous")?.unwrap_or(false);
    let reference = ResourceRef {
        kind: kind.clone(),
        namespace: namespace.clone(),
        name: name.clone(),
    };

    if state.scope.environment == kestrel_core::Environment::Prod {
        let detail = format!(
            "Environment: {}\nConnection: {} ({})\nResource: {} {}{}\nContainer: {}\nTail: {} \
             lines, previous instance: {}\nThe agent will read these logs and send them to the AI \
             model; logs may contain sensitive values and secrets are redacted best-effort.",
            state.scope.environment.label(),
            scoped.alias,
            scoped.profile.name,
            kind_label(&kind),
            namespace
                .as_deref()
                .map(|namespace| format!("{namespace}/"))
                .unwrap_or_default(),
            name,
            container.as_deref().unwrap_or("(default)"),
            tail,
            previous
        );
        require_approval(
            state,
            call_id,
            cancel,
            &scoped,
            ApprovalKind::ProdLogs,
            format!("Read Prod Kubernetes logs for `{name}`"),
            detail,
        )
        .await?;
    }

    let resource_provider = state
        .sessions
        .resource_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let target = resource_provider
        .log_target(&reference, container.as_deref())
        .ok_or_else(|| {
            ToolError::Failed(format!(
                "logs are not available for {} `{name}`",
                kind_label(&kind)
            ))
        })?;
    let log_provider = state
        .sessions
        .logs_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let request =
        LogRequest::new(target, false, Some(tail), cancel.child_token()).with_previous(previous);
    let streamed = stream_log_lines(
        log_provider,
        request,
        cancel,
        log_collect_timeout(state.limits.tool_timeout),
    )
    .await?;
    let raw = render_streamed_logs(&streamed);
    let title = format!(
        "Kubernetes logs {}{}{} on {}",
        namespace
            .as_deref()
            .map(|namespace| format!("{namespace}/"))
            .unwrap_or_default(),
        name,
        if previous { " (previous)" } else { "" },
        scoped.alias
    );
    let mut output = capped_redacted_tail_text(
        title,
        raw,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    );
    output.truncated |= streamed.timed_out;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_kind_rejects_kinds_unsupported_by_the_provider() {
        assert_eq!(map_kind(None).unwrap(), ResourceKind::Pod);
        assert_eq!(
            map_kind(Some("deployments")).unwrap(),
            ResourceKind::Deployment
        );
        assert_eq!(map_kind(Some("svc")).unwrap(), ResourceKind::Service);
        assert_eq!(map_kind(Some("ns")).unwrap(), ResourceKind::Namespace);
        for unsupported in ["statefulsets", "daemonsets", "events", "sts", "ds", "ev"] {
            let err = map_kind(Some(unsupported)).expect_err("unsupported kind must fail");
            match err {
                ToolError::Failed(message) | ToolError::InvalidInput(message) => {
                    assert!(message.contains("unsupported Kubernetes resource kind"));
                    assert!(message.contains(unsupported));
                }
                ToolError::Cancelled => panic!("unexpected cancellation"),
            }
        }
    }
}
