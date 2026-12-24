//! Redis key scanning, value previews and server INFO diagnostics.

use std::collections::HashSet;
use std::sync::Arc;

use kestrel_core::{ApprovalKind, CellValue, Environment, KeyValueProvider};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::redact;
use crate::tools::{
    ToolError, ToolOutput, ToolRunState, capped_redacted_text, optional_string, optional_u32,
    optional_u64, require_approval, required_string, resolve_scoped,
};

const SCAN_BATCH: usize = 200;
const SCAN_MAX_STEPS: usize = 20;

async fn provider_for(
    scoped: &kestrel_core::ScopedConnection,
    database: Option<u32>,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<Arc<dyn KeyValueProvider>, ToolError> {
    let provider = state
        .sessions
        .kv_for(scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    match database {
        Some(index) => provider
            .for_database(index)
            .await
            .map_err(|err| ToolError::from_core(err, cancel)),
        None => Ok(provider),
    }
}

fn database_title_suffix(database: Option<u32>) -> String {
    database
        .map(|index| format!(" (db {index})"))
        .unwrap_or_default()
}

pub(crate) async fn scan(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let pattern = optional_string(args, "pattern")?.unwrap_or_else(|| "*".to_string());
    let database = optional_u32(args, "database")?;
    let count = optional_u64(args, "count")?.unwrap_or(50).clamp(1, 50) as usize;
    let provider = provider_for(&scoped, database, state, cancel).await?;
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut steps = 0usize;
    let mut more_remain = false;
    loop {
        let page = provider
            .scan(&pattern, cursor.clone(), SCAN_BATCH)
            .await
            .map_err(|err| ToolError::from_core(err, cancel))?;
        steps += 1;
        for key in page.keys {
            if seen.insert(key.clone()) {
                keys.push(key);
            }
        }
        let next = page
            .cursor
            .map(|cursor| cursor.trim().to_string())
            .filter(|cursor| !cursor.is_empty() && cursor != "0");
        match next {
            Some(_) if keys.len() >= count || steps >= SCAN_MAX_STEPS => {
                more_remain = true;
                break;
            }
            Some(next) => cursor = Some(next),
            None => break,
        }
    }

    let overflow = keys.len() > count;
    keys.truncate(count);
    let mut body = format!("pattern: {pattern}\n");
    if keys.is_empty() {
        if more_remain {
            body.push_str("(none found in the portion scanned (more keys remain))");
        } else {
            body.push_str("(no keys matched)");
        }
    } else {
        body.push_str(&keys.join("\n"));
        if overflow || more_remain {
            body.push_str(
                "\n… more keys remain beyond scanned portion (narrow the pattern or adjust count)",
            );
        }
    }
    let mut output = capped_redacted_text(
        format!(
            "Redis keys on {}{}",
            scoped.alias,
            database_title_suffix(database)
        ),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    );
    output.truncated |= overflow || more_remain;
    Ok(output)
}

fn redact_hash_fields(text: &str) -> Option<String> {
    let Value::Object(object) = serde_json::from_str::<Value>(text).ok()? else {
        return None;
    };
    let mut redacted = serde_json::Map::with_capacity(object.len());
    for (field, value) in object {
        if redact::is_sensitive_name(&field) {
            redacted.insert(field, Value::String("[REDACTED]".to_string()));
        } else {
            redacted.insert(field, value);
        }
    }
    serde_json::to_string_pretty(&Value::Object(redacted)).ok()
}

pub(crate) async fn get(
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let key = required_string(args, "key")?;
    let database = optional_u32(args, "database")?;

    if state.policy.never_send_row_values {
        return Err(ToolError::Failed(
            "redis_get is blocked because this conversation is configured to never send row \
             values to the AI model. Use metadata-only tools such as redis_scan or redis_info \
             instead."
                .to_string(),
        ));
    }

    if state.scope.environment == Environment::Prod {
        let detail = format!(
            "Environment: {}\nConnection: {} ({})\nKey: {}\nDatabase: {}\nThe agent will read \
             this key's value and send a redacted preview to the AI model.",
            state.scope.environment.label(),
            scoped.alias,
            scoped.profile.name,
            key,
            database
                .map(|index| index.to_string())
                .unwrap_or_else(|| "(connection default)".to_string())
        );
        require_approval(
            state,
            call_id,
            cancel,
            &scoped,
            ApprovalKind::ProdDataRead,
            format!("Read Prod Redis key `{key}`"),
            detail,
        )
        .await?;
    }

    let provider = provider_for(&scoped, database, state, cancel).await?;
    let max_bytes = state.limits.max_tool_result_bytes.max(1);
    let item = provider
        .get(&key, Some(max_bytes))
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?
        .ok_or_else(|| {
            ToolError::Failed(format!(
                "key `{key}` was not found on connection `{}`",
                scoped.alias
            ))
        })?;
    let key_is_sensitive = redact::is_sensitive_name(&key);
    let value_text = if key_is_sensitive {
        "[REDACTED]".to_string()
    } else {
        match &item.value {
            CellValue::Null => "NULL".to_string(),
            CellValue::Bytes(bytes) => format!("<{} bytes>", bytes.len()),
            other => {
                let text = other.to_string();
                if item.type_name == "hash" {
                    redact_hash_fields(&text).unwrap_or(text)
                } else {
                    text
                }
            }
        }
    };
    let mut metadata = String::new();
    if let Some(size) = item.size {
        metadata.push_str(&format!("size: {size} bytes\n"));
    }
    if let Some(count) = item.item_count {
        metadata.push_str(&format!("item_count: {count}\n"));
    }
    if item.size.is_none() && item.item_count.is_none() {
        metadata.push_str("size: unknown\n");
    }
    let raw = format!(
        "key: {key}\ntype: {}\nttl: {}\n{}value:\n{}",
        item.type_name,
        item.ttl_secs
            .map(|ttl| format!("{ttl}s"))
            .unwrap_or_else(|| "none/unknown".to_string()),
        metadata,
        value_text
    );
    let title = format!(
        "Redis key {} on {}{}",
        crate::tools::shorten(&key, 80),
        scoped.alias,
        database_title_suffix(database)
    );
    let mut output = capped_redacted_text(
        title,
        raw,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    );
    output.truncated |= item.truncated;
    Ok(output)
}

pub(crate) async fn info(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let section = optional_string(args, "section")?;
    let provider = state
        .sessions
        .kv_for(&scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let body = provider
        .server_info(section.as_deref())
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let title = match section.as_deref() {
        Some(section) => format!("Redis INFO {section} on {}", scoped.alias),
        None => format!("Redis INFO on {}", scoped.alias),
    };
    Ok(capped_redacted_text(
        title,
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}
