//! Automatic cross-datasource evidence collection for stuck-queue investigations.
//!
//! When the user focuses a queue or asks a queue-incident question, this module gathers a
//! compact, numbered evidence pack before the model's first turn so it can branch accurately
//! between a dead consumer, a blocked database, a bad deploy and plain overload.

use std::sync::Arc;
use std::time::Instant;

use kestrel_core::{
    AgentEvent, AgentFocus, AgentRequest, CoreError, CoreResult, Evidence, ServiceKind,
};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::policy;
use crate::redact;
use crate::render;
use crate::tools::{self, ToolError, ToolOutput, ToolRunState};

/// Evidence pre-collected for an incident investigation.
pub(crate) struct EvidencePack {
    pub evidence: Vec<Evidence>,
    pub summary: String,
    pub tool_calls: usize,
}

struct PackTask {
    call_id: String,
    name: &'static str,
    args: Value,
}

const QUEUE_INCIDENT_KEYWORDS: &[&str] = &[
    "queue",
    "kuyruk",
    "consume",
    "unacked",
    "stuck",
    "backlog",
    "dlq",
    "dead letter",
    "dead-letter",
    "deadletter",
    "doldu",
    "birik",
];

const GENERIC_TOKENS: &[&str] = &[
    "the",
    "and",
    "for",
    "with",
    "that",
    "this",
    "are",
    "was",
    "were",
    "has",
    "have",
    "not",
    "why",
    "what",
    "how",
    "queue",
    "queues",
    "kuyruk",
    "stuck",
    "takildi",
    "takıldı",
    "backlog",
    "unacked",
    "consume",
    "consumes",
    "consumer",
    "consumers",
    "dead",
    "letter",
    "dlq",
    "error",
    "errors",
    "failed",
    "failing",
    "recent",
    "latest",
    "messages",
    "message",
    "rabbitmq",
    "rabbit",
    "pod",
    "pods",
    "log",
    "logs",
    "deployment",
    "deployments",
    "service",
    "services",
    "check",
    "inspect",
    "diagnose",
    "please",
    "help",
    "birik",
    "doldu",
    "dolan",
    "mesaj",
    "mesajlar",
    "tukendi",
    "tükendi",
];

fn prompt_mentions_queue_problem(prompt: &str) -> bool {
    let lower = prompt.to_lowercase();
    QUEUE_INCIDENT_KEYWORDS
        .iter()
        .any(|keyword| lower.contains(keyword))
}

fn matching_token(focus_queue: Option<&str>, prompt: &str) -> Option<String> {
    let candidates = focus_queue.into_iter().chain(std::iter::once(prompt));
    for candidate in candidates {
        let mut tokens = candidate
            .split(|ch: char| !(ch.is_alphanumeric() || ch == '_'))
            .map(|word| word.trim_matches('_').to_lowercase())
            .filter(|word| word.len() >= 3)
            .collect::<Vec<_>>();
        tokens.retain(|token| !GENERIC_TOKENS.contains(&token.as_str()));
        if let Some(token) = tokens.into_iter().next() {
            return Some(token);
        }
    }
    None
}

fn push_task(tasks: &mut Vec<PackTask>, name: &'static str, args: Value) {
    let index = tasks.len();
    tasks.push(PackTask {
        call_id: format!("evidence_pack_{}", index + 1),
        name,
        args,
    });
}

/// Collects a parallel stuck-queue evidence pack when the request warrants one.
pub(crate) async fn maybe_collect_queue_evidence_pack(
    request: &AgentRequest,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
    next_evidence: &mut usize,
) -> CoreResult<Option<EvidencePack>> {
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    let focused_queue = match request.focus.as_ref() {
        Some(AgentFocus::Queue {
            connection,
            vhost,
            queue,
        }) => Some((*connection, vhost.clone(), queue.clone())),
        _ => None,
    };
    let focus_queue = focused_queue
        .as_ref()
        .and_then(|(_, _, queue)| queue.as_deref())
        .map(str::trim)
        .filter(|queue| !queue.is_empty())
        .map(str::to_string);
    let rabbitmq = policy::in_scope_connections(&request.scope)
        .filter(|connection| connection.profile.kind == ServiceKind::RabbitMq)
        .cloned()
        .collect::<Vec<_>>();
    let first_turn = request.history.is_empty();
    let mentions = prompt_mentions_queue_problem(&request.prompt);
    // On later turns only collect automatically for an explicit queue-incident prompt, never
    // for casual follow-ups such as "thanks".
    if !first_turn && !mentions {
        return Ok(None);
    }
    if focus_queue.is_none() && (rabbitmq.is_empty() || !mentions) {
        return Ok(None);
    }

    let mut tasks = Vec::new();

    // 1. RabbitMQ: describe the focused queue, or list queues when no queue is focused.
    let mut rabbit_targets: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    if let Some((focus_connection, focus_vhost, focus_queue)) = focused_queue.as_ref()
        && let Some(scoped) = rabbitmq
            .iter()
            .find(|connection| connection.profile.id == *focus_connection)
    {
        let vhost = focus_vhost
            .clone()
            .or_else(|| scoped.database.clone())
            .or_else(|| scoped.profile.database.clone());
        rabbit_targets.push((scoped.alias.clone(), vhost, focus_queue.clone()));
    } else {
        for scoped in &rabbitmq {
            let vhost = scoped
                .database
                .clone()
                .or_else(|| scoped.profile.database.clone());
            rabbit_targets.push((scoped.alias.clone(), vhost, None));
        }
    }
    for (alias, vhost, queue) in rabbit_targets {
        if let Some(queue) = queue
            .as_deref()
            .map(str::trim)
            .filter(|queue| !queue.is_empty())
        {
            let vhost = vhost
                .as_deref()
                .map(str::trim)
                .filter(|vhost| !vhost.is_empty())
                .unwrap_or("/");
            push_task(
                &mut tasks,
                "queue_describe",
                json!({
                    "connection": alias,
                    "vhost": vhost,
                    "name": queue,
                }),
            );
        } else {
            let mut args = json!({ "connection": alias });
            if let Some(vhost) = vhost
                && let Some(object) = args.as_object_mut()
            {
                object.insert("vhost".to_string(), Value::String(vhost));
            }
            push_task(&mut tasks, "queue_list", args);
        }
    }

    let workload_token = matching_token(focus_queue.as_deref(), &request.prompt);

    // 2. Kubernetes across every connection in scope: unhealthy pods plus name-token workload
    //    matches.
    for scoped in policy::in_scope_connections(&request.scope)
        .filter(|connection| connection.profile.kind == ServiceKind::Kubernetes)
    {
        push_task(
            &mut tasks,
            "k8s_find",
            json!({
                "connection": scoped.alias,
                "kind": "pods",
                "unhealthy": true,
            }),
        );
        if let Some(token) = workload_token.as_deref() {
            push_task(
                &mut tasks,
                "k8s_find",
                json!({
                    "connection": scoped.alias,
                    "kind": "pods",
                    "name": token,
                }),
            );
            push_task(
                &mut tasks,
                "k8s_find",
                json!({
                    "connection": scoped.alias,
                    "kind": "deployments",
                    "name": token,
                }),
            );
        }
    }

    // 3. Jenkins across every connection in scope: latest/failed job statuses.
    for scoped in policy::in_scope_connections(&request.scope)
        .filter(|connection| connection.profile.kind == ServiceKind::Jenkins)
    {
        push_task(
            &mut tasks,
            "ci_list_jobs",
            json!({ "connection": scoped.alias }),
        );
    }

    if tasks.is_empty() {
        return Ok(None);
    }
    let cap = state.limits.max_tool_calls.clamp(1, 12);
    tasks.truncate(cap);

    for task in &tasks {
        let (label, connection) = tools::label_and_connection(task.name, &task.args, &state.scope);
        let _ = state.events.send(AgentEvent::ToolStarted {
            call_id: task.call_id.clone(),
            label,
            connection,
        });
    }

    let timeout = state.limits.tool_timeout;
    let concurrency = state.limits.max_parallel_calls.max(1);
    let mut slots: Vec<Option<(Result<ToolOutput, ToolError>, u64)>> =
        (0..tasks.len()).map(|_| None).collect();
    for (chunk_index, chunk) in tasks.chunks(concurrency).enumerate() {
        let mut set = JoinSet::new();
        for (offset, task) in chunk.iter().enumerate() {
            let index = chunk_index * concurrency + offset;
            let call_id = task.call_id.clone();
            let name = task.name;
            let args = task.args.clone();
            let state = state.clone();
            let cancel = cancel.clone();
            set.spawn(async move {
                let child_cancel = cancel.child_token();
                let started = Instant::now();
                let future = tools::execute(name, &args, &call_id, &state, child_cancel.clone());
                tokio::pin!(future);
                let result = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ToolError::Cancelled),
                    result = &mut future => result,
                    _ = tokio::time::sleep(timeout) => {
                        child_cancel.cancel();
                        Err(ToolError::Failed(format!(
                            "tool `{name}` timed out after {} ms",
                            timeout.as_millis()
                        )))
                    }
                };
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                (index, result, elapsed_ms)
            });
        }
        while let Some(joined) = set.join_next().await {
            let (index, result, elapsed_ms) = joined
                .map_err(|err| CoreError::Provider(format!("evidence pack task failed: {err}")))?;
            if let Some(slot) = slots.get_mut(index) {
                *slot = Some((result, elapsed_ms));
            }
        }
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
    }

    let mut evidence = Vec::new();
    let mut sections = Vec::new();
    let mut failures = Vec::new();
    for (task, slot) in tasks.iter().zip(slots) {
        let Some((result, elapsed_ms)) = slot else {
            continue;
        };
        match result {
            Ok(output) => {
                let title = redact::redact_secrets(&output.title);
                let body = redact::redact_secrets(&output.body);
                let (body_capped, body_truncated) =
                    render::cap_bytes(&body, state.limits.max_tool_result_bytes);
                let id = format!("E{}", *next_evidence);
                *next_evidence += 1;
                let item = Evidence {
                    id,
                    connection: output.connection,
                    title,
                    body: body_capped,
                    truncated: output.truncated || body_truncated,
                };
                evidence.push(item.clone());
                let _ = state.events.send(AgentEvent::ToolFinished {
                    call_id: task.call_id.clone(),
                    evidence: item.clone(),
                    elapsed_ms,
                });
                sections.push(format!("[{}] {}\n{}", item.id, item.title, item.body));
            }
            Err(ToolError::Cancelled) => return Err(CoreError::Cancelled),
            Err(ToolError::InvalidInput(message) | ToolError::Failed(message)) => {
                let message = redact::redact_secrets(&message);
                let _ = state.events.send(AgentEvent::ToolFailed {
                    call_id: task.call_id.clone(),
                    message: message.clone(),
                });
                failures.push(format!("{}: {}", task.name, message));
            }
        }
    }

    let mut summary = String::from(
        "Pre-collected evidence pack (automatic investigation before your first turn). Use \
         these numbered facts to branch accurately:\n",
    );
    if sections.is_empty() {
        summary.push_str("(no tool returned usable evidence)\n");
    } else {
        summary.push_str(&sections.join("\n\n"));
        summary.push('\n');
    }
    if !failures.is_empty() {
        summary.push_str("\nEvidence pack failures:\n");
        for failure in failures {
            summary.push_str(&format!("- {failure}\n"));
        }
    }
    summary.push_str(
        "\nStuck-queue branching hints:\n\
         - 0 consumers -> inspect matching pod/deployment health, previous pod logs, and recent \
         Jenkins builds.\n\
         - High unacked messages -> inspect SQL activity (sql_activity) and Redis state for \
         blocking/latency.\n\
         - Healthy consumers with publish rate far above deliver rate -> likely capacity/overload.\n\
         - Queue-to-workload name matches are hypotheses unless consumer peer hosts or pod logs \
         confirm them.\n\
         Cite returned evidence strictly as [E1], [E2], ... and state what was not checked if \
         evidence is insufficient.\n",
    );

    Ok(Some(EvidencePack {
        evidence,
        summary,
        tool_calls: tasks.len(),
    }))
}
