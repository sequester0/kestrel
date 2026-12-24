//! RabbitMQ queue discovery, diagnostics and careful message peeking.

use std::sync::Arc;

use kestrel_core::{ApprovalKind, CoreError, QueueDetails};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::redact;
use crate::tools::{
    ToolError, ToolOutput, ToolRunState, capped_redacted_text, optional_string, optional_u64,
    require_approval, required_string, resolve_scoped,
};

fn rate(value: Option<f64>) -> String {
    value
        .map(|value| format!("{value:.2}"))
        .unwrap_or_else(|| "-".to_string())
}

fn text(value: Option<&str>) -> &str {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("-")
}

pub(crate) async fn list(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let vhost = optional_string(args, "vhost")?;
    let filter = optional_string(args, "filter")?.map(|filter| filter.to_lowercase());
    let provider = state
        .sessions
        .queue_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;

    let vhosts = provider
        .list_vhosts()
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let target_vhosts = match vhost.clone() {
        Some(vhost) => vec![vhost],
        None => vhosts.clone(),
    };

    let mut lines = vec![format!(
        "vhosts: {}",
        if vhosts.is_empty() {
            "(none)".to_string()
        } else {
            vhosts.join(", ")
        }
    )];
    let mut rows = Vec::new();
    let mut errors = Vec::new();
    for target in target_vhosts {
        match provider.list_queues(&target).await {
            Ok(queues) => {
                for queue in queues {
                    if let Some(filter) = filter.as_deref()
                        && !queue.name.to_lowercase().contains(filter)
                    {
                        continue;
                    }
                    rows.push(format!(
                        "{} | {} | {} | {} | {} | {} | {} | {}",
                        queue.vhost,
                        queue.name,
                        text(Some(queue.state.as_str())),
                        queue.messages_ready,
                        queue.messages_unacked,
                        queue.consumers,
                        rate(queue.publish_rate),
                        rate(queue.deliver_rate)
                    ));
                }
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                errors.push(format!(
                    "{}: {}",
                    target,
                    crate::tools::safe_core_error_message(&err)
                ));
            }
        }
    }
    rows.sort();
    rows.truncate(100);
    let mut section = String::new();
    if rows.is_empty() {
        section.push_str("(no matching queues)");
    } else {
        section.push_str(
            "vhost | name | state | ready | unacked | consumers | publish/s | deliver/s\n",
        );
        section.push_str(&rows.join("\n"));
    }
    if !errors.is_empty() {
        section.push_str("\nerrors:\n");
        section.push_str(&errors.join("\n"));
    }
    lines.push(section);
    Ok(capped_redacted_text(
        format!("Queues on {}", scoped.alias),
        lines.join("\n\n"),
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

fn render_details(details: &QueueDetails) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "queue: {} (vhost {})\n",
        details.name, details.vhost
    ));
    out.push_str(&format!(
        "type: {}, state: {}\n",
        text(details.queue_type.as_deref()),
        text(details.state.as_deref())
    ));
    out.push_str(&format!(
        "messages: ready={} unacked={}\n",
        details.messages_ready, details.messages_unacked
    ));
    out.push_str(&format!(
        "rates: publish={} deliver={} ack={}\n",
        rate(details.publish_rate),
        rate(details.deliver_rate),
        rate(details.ack_rate)
    ));
    out.push_str(&format!("policy: {}\n", text(details.policy.as_deref())));
    out.push_str(&format!(
        "dead-letter: exchange={} routing_key={}\n",
        text(details.dead_letter_exchange.as_deref()),
        text(details.dead_letter_routing_key.as_deref())
    ));
    out.push_str(&format!("consumers: {}\n", details.consumers.len()));
    for consumer in &details.consumers {
        out.push_str(&format!(
            "  - tag={} channel={} peer_host={} prefetch={} ack_required={}\n",
            text(Some(consumer.tag.as_str())),
            text(Some(consumer.channel_name.as_str())),
            text(consumer.peer_host.as_deref()),
            consumer
                .prefetch_count
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string()),
            consumer.ack_required
        ));
    }
    out.push_str(&format!("bindings: {}\n", details.bindings.len()));
    for binding in &details.bindings {
        out.push_str(&format!(
            "  - {} -> {}\n",
            text(Some(binding.source.as_str())),
            text(Some(binding.routing_key.as_str()))
        ));
    }
    out.trim_end().to_string()
}

pub(crate) async fn describe(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let vhost = required_string(args, "vhost")?;
    let name = required_string(args, "name")?;
    let provider = state
        .sessions
        .queue_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let details = provider
        .describe_queue(&vhost, &name)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    Ok(capped_redacted_text(
        format!("Queue {} on {}", shorten_name(&name), scoped.alias),
        render_details(&details),
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

pub(crate) async fn peek(
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    if state.policy.never_send_row_values {
        return Err(ToolError::Failed(
            "queue_peek is blocked because this conversation is configured to never send row \
             values to the AI model (message payloads are treated as row-like values). Use \
             queue_describe, queue_list or Kubernetes/Jenkins logs instead; logs remain allowed \
             with best-effort secret redaction and Prod approval."
                .to_string(),
        ));
    }
    let scoped = resolve_scoped(args, state)?;
    let vhost = required_string(args, "vhost")?;
    let name = required_string(args, "name")?;
    let count = optional_u64(args, "count")?.unwrap_or(1).clamp(1, 5) as usize;
    let provider = state
        .sessions
        .queue_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;

    // Only classic queues may be peeked: quorum queues track delivery counts per message and
    // ack_requeue_true can increment them or even dead-letter messages, while unknown or
    // unsupported queue types cannot be proven safe. Refuse before asking for approval.
    match provider.describe_queue(&vhost, &name).await {
        Ok(details) => {
            let queue_type = details
                .queue_type
                .as_deref()
                .map(str::trim)
                .filter(|kind| !kind.is_empty());
            match queue_type {
                Some(kind) if kind.eq_ignore_ascii_case("classic") => {}
                Some(kind) if kind.eq_ignore_ascii_case("quorum") => {
                    return Err(ToolError::Failed(format!(
                        "queue_peek is blocked for quorum queue `{name}`: peeking a quorum queue \
                         increments delivery counts and can dead-letter messages. Use \
                         queue_describe, queue_list, Kubernetes logs, or SQL/Redis diagnostics \
                         instead."
                    )));
                }
                Some(kind) => {
                    return Err(ToolError::Failed(format!(
                        "queue_peek is blocked for queue `{name}` of type `{kind}`: only explicit \
                         classic queues can be peeked safely. Use queue_describe, queue_list or \
                         log diagnostics instead."
                    )));
                }
                None => {
                    return Err(ToolError::Failed(format!(
                        "queue_peek is blocked for queue `{name}` because its queue type is \
                         unknown; only explicit classic queues can be peeked safely. Use \
                         queue_describe, queue_list or log diagnostics instead."
                    )));
                }
            }
        }
        Err(CoreError::Unsupported(_)) => {
            return Err(ToolError::Failed(format!(
                "queue_peek is blocked for queue `{name}` because queue details are not supported \
                 by this provider; only explicit classic queues can be peeked safely."
            )));
        }
        Err(err) => return Err(ToolError::from_core(err, cancel)),
    }

    let detail = format!(
        "Environment: {}\nConnection: {} ({})\nQueue: {} (vhost {})\nCount: {}\n\
         Peeking uses ack_requeue_true without acknowledging: messages are marked as redelivered \
         and delivery counts may increment. This action requires explicit approval on every call \
         and can never be approved for the whole chat.",
        state.scope.environment.label(),
        scoped.alias,
        scoped.profile.name,
        name,
        vhost,
        count
    );
    require_approval(
        state,
        call_id,
        cancel,
        &scoped,
        ApprovalKind::QueuePeek,
        format!("Peek {count} message(s) from queue `{name}`"),
        detail,
    )
    .await?;

    let messages = provider
        .peek_messages(&vhost, &name, count)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let mut body = String::new();
    if messages.is_empty() {
        body.push_str("(no messages returned)");
    }
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            body.push_str("\n\n");
        }
        let payload = redact::redact_secrets(&message.payload);
        body.push_str(&format!(
            "#{} exchange={} routing_key={} redelivered={} encoding={}\npayload: {}\n",
            index + 1,
            text(Some(message.exchange.as_str())),
            text(Some(message.routing_key.as_str())),
            message.redelivered,
            text(Some(message.payload_encoding.as_str())),
            payload
        ));
        if !message.properties.is_empty() {
            let properties = message
                .properties
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
                .join(", ");
            body.push_str(&format!(
                "properties: {}\n",
                redact::redact_secrets(&properties)
            ));
        }
    }
    Ok(capped_redacted_text(
        format!(
            "Peeked {} message(s) from {} on {}",
            messages.len(),
            shorten_name(&name),
            scoped.alias
        ),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

fn shorten_name(name: &str) -> String {
    crate::tools::shorten(name, 80)
}
