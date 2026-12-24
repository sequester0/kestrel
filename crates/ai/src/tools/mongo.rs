//! Read-only MongoDB discovery and document lookup tools.

use std::sync::Arc;
use std::time::Duration;

use kestrel_core::{
    ApprovalKind, CollectionType, DocumentFindRequest, DocumentPage, DocumentProvider, Environment,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::policy;
use crate::redact;
use crate::tools::{
    ToolError, ToolOutput, ToolRunState, capped_redacted_text, optional_string, optional_u64,
    require_approval, required_string, resolve_scoped, shorten,
};

const FIND_DEFAULT_LIMIT: u64 = 10;
const FIND_MAX_LIMIT: u64 = 20;
const FIND_TIMEOUT: Duration = Duration::from_secs(10);

const FORBIDDEN_OPERATORS: [&str; 3] = ["$where", "$function", "$accumulator"];
const ALLOWED_PROJECTION_OPERATORS: [&str; 3] = ["$slice", "$elemMatch", "$meta"];

async fn provider_for(
    scoped: &kestrel_core::ScopedConnection,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<Arc<dyn DocumentProvider>, ToolError> {
    state
        .sessions
        .document_for(scoped)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))
}

fn compare_names(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

fn collection_type_label(kind: &CollectionType) -> String {
    match kind {
        CollectionType::Collection => "collection".to_string(),
        CollectionType::View => "view".to_string(),
        CollectionType::TimeSeries => "timeseries".to_string(),
        CollectionType::Other(other) => other.clone(),
    }
}

pub(crate) async fn list_databases(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let provider = provider_for(&scoped, state, cancel).await?;
    let mut databases = provider
        .list_databases()
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    databases.sort_by(|left, right| compare_names(left, right));
    let body = if databases.is_empty() {
        "(no databases)".to_string()
    } else {
        databases.join("\n")
    };
    Ok(capped_redacted_text(
        format!("MongoDB databases on {}", scoped.alias),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

pub(crate) async fn list_collections(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let database = required_string(args, "database")?;
    let filter = optional_string(args, "filter")?.map(|filter| filter.to_lowercase());
    let provider = provider_for(&scoped, state, cancel).await?;
    let mut collections = provider
        .list_collections(&database)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    if let Some(filter) = filter.as_deref() {
        collections.retain(|collection| collection.name.to_lowercase().contains(filter));
    }
    collections.sort_by(|left, right| compare_names(&left.name, &right.name));

    let mut body = format!("database: {database}\n");
    if collections.is_empty() {
        body.push_str(if filter.is_some() {
            "(no matching collections)"
        } else {
            "(no collections)"
        });
    } else {
        body.push_str("name | type | doc_count_estimate\n");
        for collection in collections {
            body.push_str(&format!(
                "{} | {} | {}\n",
                collection.name,
                collection_type_label(&collection.collection_type),
                collection
                    .doc_count_estimate
                    .map(|count| count.to_string())
                    .unwrap_or_else(|| "-".to_string())
            ));
        }
        while body.ends_with('\n') {
            body.pop();
        }
    }
    Ok(capped_redacted_text(
        format!(
            "MongoDB collections in {} on {}",
            shorten(&database, 60),
            scoped.alias
        ),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

pub(crate) async fn list_indexes(
    args: &Value,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    let scoped = resolve_scoped(args, state)?;
    let database = required_string(args, "database")?;
    let collection = required_string(args, "collection")?;
    let hide_partial_filter = state.policy.never_send_row_values;
    let provider = provider_for(&scoped, state, cancel).await?;
    let mut indexes = provider
        .list_indexes(&database, &collection)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    indexes.sort_by(|left, right| compare_names(&left.name, &right.name));

    let mut body = format!("database: {database}\ncollection: {collection}\n");
    if indexes.is_empty() {
        body.push_str("(no indexes)");
    } else {
        for index in indexes {
            body.push_str(&format!("index: {}\n", index.name));
            let keys = if index.keys.is_empty() {
                "(none)".to_string()
            } else {
                index
                    .keys
                    .iter()
                    .map(|(key, direction)| format!("{key} ({direction})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            body.push_str(&format!("  keys: {keys}\n"));
            body.push_str(&format!("  unique: {}\n", index.unique));
            body.push_str(&format!("  sparse: {}\n", index.sparse));
            body.push_str(&format!(
                "  ttl: {}\n",
                index
                    .ttl_seconds
                    .map(|seconds| format!("{seconds}s"))
                    .unwrap_or_else(|| "none".to_string())
            ));
            if !hide_partial_filter
                && let Some(partial) = index
                    .partial_filter_ejson
                    .as_deref()
                    .map(str::trim)
                    .filter(|partial| !partial.is_empty())
            {
                body.push_str(&format!("  partial_filter: {partial}\n"));
            }
        }
        while body.ends_with('\n') {
            body.pop();
        }
    }
    Ok(capped_redacted_text(
        format!(
            "MongoDB indexes on {}.{} ({})",
            shorten(&database, 60),
            shorten(&collection, 80),
            scoped.alias
        ),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    ))
}

fn validate_document_argument(
    label: &str,
    text: Option<String>,
) -> Result<Option<String>, ToolError> {
    let Some(text) = text else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        ToolError::Failed(format!("argument `{label}` must be valid JSON: {err}"))
    })?;
    if !parsed.is_object() {
        return Err(ToolError::Failed(format!(
            "argument `{label}` must be a JSON object"
        )));
    }
    reject_forbidden_operators(&parsed, label)?;
    Ok(Some(trimmed.to_string()))
}

fn validate_projection_argument(text: Option<String>) -> Result<Option<String>, ToolError> {
    let Some(text) = validate_document_argument("projection", text)? else {
        return Ok(None);
    };
    let parsed: Value = serde_json::from_str(&text).map_err(|err| {
        ToolError::InvalidInput(format!("argument `projection` must be valid JSON: {err}"))
    })?;
    let object = parsed.as_object().ok_or_else(|| {
        ToolError::InvalidInput("argument `projection` must be a JSON object".to_string())
    })?;
    for (field, value) in object {
        let allowed = match value {
            Value::Bool(_) => true,
            Value::Number(number) => number
                .as_i64()
                .is_some_and(|value| value == 0 || value == 1),
            Value::Object(operators) => {
                operators.len() == 1
                    && operators.keys().next().is_some_and(|operator| {
                        ALLOWED_PROJECTION_OPERATORS.contains(&operator.as_str())
                    })
            }
            _ => false,
        };
        if !allowed {
            return Err(ToolError::InvalidInput(format!(
                "argument `projection` field `{field}` must be 0, 1, a boolean, or a single \
                 allowed operator ($slice, $elemMatch, $meta); expression aliases are not allowed"
            )));
        }
    }
    Ok(Some(text))
}

fn reject_forbidden_operators(value: &Value, label: &str) -> Result<(), ToolError> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                if FORBIDDEN_OPERATORS.contains(&key.as_str()) {
                    return Err(ToolError::Failed(format!(
                        "argument `{label}` uses the forbidden MongoDB operator `{key}`"
                    )));
                }
                reject_forbidden_operators(child, label)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                reject_forbidden_operators(item, label)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn redact_sensitive_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                if redact::is_sensitive_name(key) {
                    *child = Value::String("[REDACTED]".to_string());
                } else {
                    redact_sensitive_fields(child);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_sensitive_fields(item);
            }
        }
        _ => {}
    }
}

fn redact_document_json(text: &str) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(mut value) => {
            redact_sensitive_fields(&mut value);
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| redact::redact_secrets(text))
        }
        Err(_) => redact::redact_secrets(text),
    }
}

fn render_page(database: &str, collection: &str, limit: u32, page: &DocumentPage) -> String {
    let mut body = format!(
        "database: {database}\ncollection: {collection}\nlimit: {limit}\nreturned: {}\nhas_more: {}\n",
        page.documents.len(),
        page.has_more
    );
    if let Some(total) = page.total {
        if page.total_is_estimate {
            body.push_str(&format!("total: {total} (estimate)\n"));
        } else {
            body.push_str(&format!("total: {total}\n"));
        }
    }
    body.push_str(&format!("elapsed_ms: {}\n", page.elapsed_ms));
    if page.documents.is_empty() {
        body.push_str("(no matching documents)");
        return body;
    }
    body.push_str("documents:\n");
    for (index, document) in page.documents.iter().enumerate() {
        let text = if document.relaxed.trim().is_empty() {
            &document.canonical
        } else {
            &document.relaxed
        };
        body.push_str(&format!(
            "--- document {} ---\n{}\n",
            index + 1,
            redact_document_json(text)
        ));
    }
    while body.ends_with('\n') {
        body.pop();
    }
    body
}

pub(crate) async fn find(
    args: &Value,
    call_id: &str,
    state: &Arc<ToolRunState>,
    cancel: &CancellationToken,
) -> Result<ToolOutput, ToolError> {
    // Policy check first: never request approval or touch the provider when row values are
    // forbidden.
    policy::ensure_row_values_allowed(&state.policy, "mongo_find").map_err(ToolError::Failed)?;

    let scoped = resolve_scoped(args, state)?;
    let database = required_string(args, "database")?;
    let collection = required_string(args, "collection")?;
    let filter = validate_document_argument("filter", optional_string(args, "filter")?)?;
    let sort = validate_document_argument("sort", optional_string(args, "sort")?)?;
    let projection = validate_projection_argument(optional_string(args, "projection")?)?;
    let limit = optional_u64(args, "limit")?
        .unwrap_or(FIND_DEFAULT_LIMIT)
        .clamp(1, FIND_MAX_LIMIT) as u32;

    if state.scope.environment == Environment::Prod {
        let detail = format!(
            "Environment: {}\nConnection: {} ({})\nDatabase: {}\nCollection: {}\nFilter: {}\n\
             Sort: {}\nProjection: {}\nLimit: {}\nThe agent will run this read-only find and \
             send redacted documents to the AI model.",
            state.scope.environment.label(),
            scoped.alias,
            scoped.profile.name,
            database,
            collection,
            filter.as_deref().unwrap_or("(none)"),
            sort.as_deref().unwrap_or("(none)"),
            projection.as_deref().unwrap_or("(none)"),
            limit
        );
        require_approval(
            state,
            call_id,
            cancel,
            &scoped,
            ApprovalKind::ProdDataRead,
            format!("Read Prod MongoDB documents from `{database}.{collection}`"),
            detail,
        )
        .await?;
    }

    let provider = provider_for(&scoped, state, cancel).await?;
    let request = DocumentFindRequest {
        database: database.clone(),
        collection: collection.clone(),
        filter,
        sort,
        projection,
        limit,
        skip: 0,
        timeout: FIND_TIMEOUT,
        cancel: Some(cancel.clone()),
        read_only: true,
    };
    let page = provider
        .find_documents(request)
        .await
        .map_err(|err| ToolError::from_core(err, cancel))?;
    let body = render_page(&database, &collection, limit, &page);
    let mut output = capped_redacted_text(
        format!(
            "MongoDB documents from {}.{} on {}",
            shorten(&database, 60),
            shorten(&collection, 80),
            scoped.alias
        ),
        body,
        Some(scoped.profile.id),
        state.limits.max_tool_result_bytes,
    );
    output.truncated |= page.has_more;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{redact_document_json, validate_document_argument, validate_projection_argument};

    #[test]
    fn rejects_forbidden_operators_at_any_nesting_depth() {
        for filter in [
            json!({"$where": "this.x > 1"}).to_string(),
            json!({"$expr": {"$function": {"body": "function() { return true; }"}}}).to_string(),
            json!({"$and": [{"nested": {"$accumulator": {}}}]}).to_string(),
            json!({"items": [{"deep": [{"$where": "true"}]}]}).to_string(),
        ] {
            let err = validate_document_argument("filter", Some(filter.clone()))
                .expect_err("forbidden operator must be rejected");
            let message = match err {
                crate::tools::ToolError::Failed(message) => message,
                other => panic!("unexpected error: {other:?}"),
            };
            assert!(message.contains("forbidden MongoDB operator"), "{message}");
        }
    }

    #[test]
    fn validates_json_document_arguments() {
        assert_eq!(
            validate_document_argument("filter", Some(r#"{"active":true}"#.to_string())).unwrap(),
            Some(r#"{"active":true}"#.to_string())
        );
        assert_eq!(validate_document_argument("filter", None).unwrap(), None);
        assert!(validate_document_argument("filter", Some("not json".to_string())).is_err());
        assert!(validate_document_argument("filter", Some("[1,2]".to_string())).is_err());
        assert!(
            validate_document_argument(
                "sort",
                Some(r#"{"$and":[{"secret":{"$where":"true"}}]}"#.to_string())
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_projection_expression_aliases_but_accepts_supported_forms() {
        let err = validate_projection_argument(Some(r#"{"x":"$password"}"#.to_string()))
            .expect_err("expression alias must be rejected");
        match err {
            crate::tools::ToolError::InvalidInput(message) => {
                assert!(message.contains("expression aliases"), "{message}");
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(
            validate_projection_argument(Some(
                r#"{"name":1,"_id":0,"tags":{"$slice":2}}"#.to_string()
            ))
            .unwrap()
            .is_some()
        );
        assert!(
            validate_projection_argument(Some(
                r#"{"active":true,"meta":{"$meta":"textScore"},"items":{"$elemMatch":{"qty":1}}}"#
                    .to_string()
            ))
            .unwrap()
            .is_some()
        );
        assert!(
            validate_projection_argument(Some(r#"{"x":{"$toString":"$password"}}"#.to_string()))
                .is_err()
        );
        assert!(
            validate_projection_argument(Some(
                r#"{"x":{"$slice":1,"$meta":"textScore"}}"#.to_string()
            ))
            .is_err()
        );
        assert!(validate_projection_argument(Some(r#"{"x":2}"#.to_string())).is_err());
    }

    #[test]
    fn redacts_sensitive_fields_recursively() {
        let redacted = redact_document_json(
            r#"{
                "name": "alice",
                "password": "hunter2",
                "profile": {
                    "email": "alice@example.com",
                    "token": "tok-123",
                    "nested": [{"client_secret": "s3cr3t", "ok": 1}]
                },
                "items": [{"api_key": "key-456", "qty": 2}]
            }"#,
        );
        assert!(redacted.contains("alice"), "{redacted}");
        assert!(!redacted.contains("alice@example.com"), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");
        assert!(!redacted.contains("hunter2"), "{redacted}");
        assert!(!redacted.contains("tok-123"), "{redacted}");
        assert!(!redacted.contains("s3cr3t"), "{redacted}");
        assert!(!redacted.contains("key-456"), "{redacted}");
    }
}
