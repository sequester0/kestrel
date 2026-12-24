//! MinIO/S3 bucket and object listing plus guarded UTF-8 object previews.

use std::sync::Arc;

use kestrel_core::{ApprovalKind, Environment};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::redact;
use crate::render;
use crate::tools::{
    ToolError, ToolOutput, ToolRunState, capped_redacted_text, optional_string, optional_u64,
    require_approval, required_string, resolve_scoped,
};

pub(crate) async fn list(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let bucket = optional_string(args, "bucket")?;
    let prefix = optional_string(args, "prefix")?;
    let limit = optional_u64(args, "limit")?.unwrap_or(50).clamp(1, 50) as usize;
    let provider = state
        .sessions
        .bucket_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;

    match bucket {
        None => {
            let buckets = provider
                .list_buckets()
                .await
                .map_err(|err| ToolError::from_core(err, cancel))?;
            let total = buckets.len();
            let mut body = if buckets.is_empty() {
                "(no buckets)".to_string()
            } else {
                buckets
                    .into_iter()
                    .take(limit)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if total > limit {
                body.push_str(&format!("\n… {} more buckets omitted", total - limit));
            }
            let mut out = capped_redacted_text(
                format!("Object storage buckets on {}", scoped.alias),
                body,
                Some(scoped.profile.id),
                state.limits.max_tool_result_bytes,
            );
            out.truncated |= total > limit;
            Ok(out)
        }
        Some(bucket) => {
            let (entries, cursor) = provider
                .list_objects(&bucket, prefix.as_deref(), None, limit)
                .await
                .map_err(|err| ToolError::from_core(err, cancel))?;
            let total = entries.len();
            let mut rows = Vec::new();
            for entry in entries.into_iter().take(limit) {
                let kind = if entry.is_prefix { "DIR" } else { "OBJECT" };
                let size = if entry.is_prefix {
                    "-".to_string()
                } else {
                    entry.size.to_string()
                };
                let modified = entry.modified.as_deref().unwrap_or("-");
                rows.push(format!("{kind} | {} | {size} | {modified}", entry.key));
            }
            let mut body = String::new();
            if let Some(prefix) = prefix.as_deref() {
                body.push_str(&format!("prefix: {prefix}\n"));
            }
            if rows.is_empty() {
                body.push_str("(no objects)");
            } else {
                body.push_str("type | key | size | modified\n");
                body.push_str(&rows.join("\n"));
                if total > limit || cursor.is_some() {
                    body.push_str("\n… more objects exist (use a more specific prefix)");
                }
            }
            let mut out = capped_redacted_text(
                format!("Objects in bucket {} on {}", bucket, scoped.alias),
                body,
                Some(scoped.profile.id),
                state.limits.max_tool_result_bytes,
            );
            out.truncated |= total > limit || cursor.is_some();
            Ok(out)
        }
    }
}

pub(crate) async fn read_text(
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let bucket = required_string(args, "bucket")?;
    let key = required_string(args, "key")?;
    let max_bytes = optional_u64(args, "max_bytes")?
        .unwrap_or(8192)
        .clamp(1, 8192) as usize;

    if state.policy.never_send_row_values {
        return Err(ToolError::Failed(
            "s3_read_text is blocked because this conversation is configured to never send row \
             values to the AI model. Use metadata-only tools such as s3_list instead."
                .to_string(),
        ));
    }

    if state.scope.environment == Environment::Prod {
        let detail = format!(
            "Environment: {}\nConnection: {} ({})\nObject: {}/{}\nMax bytes: {}\nThe agent will \
             read this object and send a redacted UTF-8 preview to the AI model.",
            state.scope.environment.label(),
            scoped.alias,
            scoped.profile.name,
            bucket,
            key,
            max_bytes
        );
        require_approval(
            state,
            call_id,
            cancel,
            &scoped,
            ApprovalKind::ProdDataRead,
            format!("Read Prod object `{bucket}/{key}`"),
            detail,
        )
        .await?;
    }

    let provider = state
        .sessions
        .bucket_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let data = provider
        .get_object(&bucket, &key, Some(max_bytes as u64))
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let text = match std::str::from_utf8(&data.bytes) {
        Ok(text) if !text.contains('\0') => text,
        _ => {
            return Err(ToolError::Failed(format!(
                "object `{bucket}/{key}` is not UTF-8 text; binary payloads are not supported"
            )));
        }
    };
    let redacted = redact::redact_secrets(text);
    let (preview, cut) = render::cap_bytes(&redacted, max_bytes);
    let body = format!(
        "bucket: {bucket}\nkey: {key}\nsize: {} bytes\ncontent_type: {}\n---\n{preview}",
        data.size,
        data.content_type.as_deref().unwrap_or("unknown")
    );
    let title = format!(
        "Object text {}/{} on {}",
        bucket,
        crate::tools::shorten(&key, 80),
        scoped.alias
    );
    let mut out = capped_redacted_text(
        title,
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    );
    out.truncated |= data.truncated || cut;
    Ok(out)
}
