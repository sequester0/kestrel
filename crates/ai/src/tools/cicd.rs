//! Jenkins job/build discovery, build diagnostics and guarded build log tailing.

use std::sync::Arc;

use kestrel_core::{ApprovalKind, BuildSummary, Environment, LogRequest, LogTarget, ResourceKind};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::tools::{
    ToolError, ToolOutput, ToolRunState, capped_redacted_tail_text, capped_redacted_text,
    log_collect_timeout, optional_string, optional_u64, render_streamed_logs, require_approval,
    required_string, resolve_scoped, stream_log_lines,
};

fn build_status_label(build: &BuildSummary) -> &'static str {
    if build.building {
        "Running"
    } else {
        build.status.label()
    }
}

fn required_build_number(args: &Value) -> Result<u64, ToolError> {
    optional_u64(args, "number")?
        .ok_or_else(|| ToolError::Failed("missing required argument `number`".to_string()))
}

pub(crate) async fn list_jobs(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let folder = optional_string(args, "folder")?;
    let filter = optional_string(args, "filter")?.map(|filter| filter.to_lowercase());
    let provider = state
        .sessions
        .cicd_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let jobs = provider
        .list_jobs(folder.as_deref())
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let mut rows = Vec::new();
    for job in jobs {
        if let Some(filter) = filter.as_deref()
            && !job.name.to_lowercase().contains(filter)
            && !job.full_name.to_lowercase().contains(filter)
        {
            continue;
        }
        let kind = if job.is_folder { "folder" } else { "job" };
        let last_build = job
            .last_build
            .map(|number| format!("#{number}"))
            .unwrap_or_else(|| "-".to_string());
        rows.push(format!(
            "{} | {} | {} | {} | {}",
            job.status.label(),
            last_build,
            kind,
            job.name,
            job.full_name
        ));
    }
    let total = rows.len();
    rows.truncate(100);
    let mut body = if rows.is_empty() {
        "(no matching jobs)".to_string()
    } else {
        format!(
            "status | last_build | kind | name | full_name\n{}",
            rows.join("\n")
        )
    };
    if total > rows.len() {
        body.push_str(&format!("\n… {} more jobs omitted", total - rows.len()));
    }
    let mut output = capped_redacted_text(
        format!("Jenkins jobs on {}", scoped.alias),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    );
    output.truncated |= total > rows.len();
    Ok(output)
}

pub(crate) async fn list_builds(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let job = required_string(args, "job")?;
    let limit = optional_u64(args, "limit")?.unwrap_or(10).clamp(1, 10) as usize;
    let provider = state
        .sessions
        .cicd_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let builds = provider
        .list_builds(&job, limit)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let total = builds.len();
    let mut rows = Vec::new();
    for build in builds.iter().take(limit) {
        let timestamp = build
            .timestamp_ms
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let duration = build
            .duration_ms
            .map(|value| format!("{value} ms"))
            .unwrap_or_else(|| "-".to_string());
        rows.push(format!(
            "#{} | {} | {} | {}",
            build.number,
            build_status_label(build),
            timestamp,
            duration
        ));
    }
    let mut body = if rows.is_empty() {
        "(no builds)".to_string()
    } else {
        format!(
            "number | result | timestamp_ms | duration\n{}",
            rows.join("\n")
        )
    };
    if total > rows.len() {
        body.push_str(&format!("\n… {} more builds omitted", total - rows.len()));
    }
    Ok(capped_redacted_text(
        format!(
            "Jenkins builds for {} on {}",
            crate::tools::shorten(&job, 80),
            scoped.alias
        ),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

pub(crate) async fn describe_build(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let job = required_string(args, "job")?;
    let number = required_build_number(args)?;
    let provider = state
        .sessions
        .cicd_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let details = provider
        .describe_build(&job, number)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let mut body = String::new();
    body.push_str(&format!("job: {}\n", details.job));
    body.push_str(&format!("number: #{}\n", details.number));
    body.push_str(&format!(
        "result: {}\n",
        if details.building && details.result.is_none() {
            "BUILDING".to_string()
        } else {
            details.result.as_deref().unwrap_or("(unknown)").to_string()
        }
    ));
    body.push_str(&format!("building: {}\n", details.building));
    body.push_str(&format!(
        "timestamp_ms: {}\n",
        details
            .timestamp_ms
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    body.push_str(&format!(
        "duration_ms: {}\n",
        details
            .duration_ms
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string())
    ));
    body.push_str(&format!("causes: {}\n", details.causes.len()));
    for cause in &details.causes {
        body.push_str(&format!("  - {cause}\n"));
    }
    body.push_str(&format!("commits: {}\n", details.commits.len()));
    for commit in &details.commits {
        body.push_str(&format!(
            "  - {} by {}: {}\n",
            commit.id, commit.author, commit.message
        ));
    }
    body.push_str(&format!("parameters: {}\n", details.parameters.len()));
    for parameter in &details.parameters {
        body.push_str(&format!("  - {}={}\n", parameter.name, parameter.value));
    }
    Ok(capped_redacted_text(
        format!(
            "Jenkins build {} #{} on {}",
            crate::tools::shorten(&job, 80),
            number,
            scoped.alias
        ),
        body.trim_end(),
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

pub(crate) async fn build_log(
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let job = required_string(args, "job")?;
    let number = required_build_number(args)?;
    let tail = optional_u64(args, "tail")?.unwrap_or(200).clamp(1, 200) as usize;

    if state.scope.environment == Environment::Prod {
        let detail = format!(
            "Environment: {}\nConnection: {} ({})\nJob: {}\nBuild: #{}\nTail: {} lines\nThe agent \
             will read this build log and send it to the AI model; logs may contain sensitive \
             values and secrets are redacted best-effort.",
            state.scope.environment.label(),
            scoped.alias,
            scoped.profile.name,
            job,
            number,
            tail
        );
        require_approval(
            state,
            call_id,
            cancel,
            &scoped,
            ApprovalKind::ProdLogs,
            format!("Read Prod Jenkins build log {job} #{number}"),
            detail,
        )
        .await?;
    }

    let provider = state
        .sessions
        .logs_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let target = LogTarget::new(number.to_string())
        .with_kind(ResourceKind::Other("Build".to_string()))
        .with_namespace(job.clone());
    let request = LogRequest::new(target, false, Some(tail), cancel.child_token());
    let streamed = stream_log_lines(
        provider,
        request,
        cancel,
        log_collect_timeout(state.limits.tool_timeout),
    )
    .await?;
    let raw = render_streamed_logs(&streamed);
    let mut output = capped_redacted_tail_text(
        format!(
            "Jenkins build log {} #{} on {}",
            crate::tools::shorten(&job, 80),
            number,
            scoped.alias
        ),
        raw,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    );
    output.truncated |= streamed.timed_out;
    Ok(output)
}
