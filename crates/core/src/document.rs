//! Document database capability and transfer types (MongoDB).
//!
//! These types form the transport boundary between the UI and document providers. Raw document
//! contents are deliberately excluded from `Debug` output so logs and error reports never leak
//! potentially sensitive data.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::error::{CoreError, CoreResult};

/// Kind of a collection-like namespace in a document database.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CollectionType {
    /// A regular collection.
    Collection,
    /// A read-only view or on-demand materialized view.
    View,
    /// A time-series collection.
    TimeSeries,
    /// Any other collection type reported by the server.
    Other(String),
}

/// Reference to a collection inside a database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionRef {
    /// Collection name.
    pub name: String,
    /// Collection kind.
    pub collection_type: CollectionType,
    /// Estimated document count, when the server reports one.
    pub doc_count_estimate: Option<u64>,
}

/// Metadata for one index on a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionIndexInfo {
    /// Index name.
    pub name: String,
    /// Ordered key specification as `(field, direction)` pairs.
    pub keys: Vec<(String, String)>,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
    /// Whether the index is sparse.
    pub sparse: bool,
    /// TTL expiry in seconds, when the index is a TTL index.
    pub ttl_seconds: Option<i64>,
    /// Partial filter expression in Extended JSON, when the index is partial.
    pub partial_filter_ejson: Option<String>,
}

/// Request for a paginated `find` query.
#[derive(Debug, Clone)]
pub struct DocumentFindRequest {
    /// Database to query.
    pub database: String,
    /// Collection to query.
    pub collection: String,
    /// Filter document as JSON/EJSON text.
    pub filter: Option<String>,
    /// Sort specification as JSON/EJSON text.
    pub sort: Option<String>,
    /// Projection specification as JSON/EJSON text.
    pub projection: Option<String>,
    /// Maximum number of documents to return.
    pub limit: u32,
    /// Number of documents to skip.
    pub skip: u64,
    /// Overall deadline for the operation.
    pub timeout: Duration,
    /// Token used to cancel the operation.
    pub cancel: Option<CancellationToken>,
    /// When set, mutations must be blocked regardless of the connection default.
    pub read_only: bool,
}

/// Request for a paginated aggregation pipeline.
#[derive(Debug, Clone)]
pub struct DocumentAggregateRequest {
    /// Database to query.
    pub database: String,
    /// Collection the pipeline runs against.
    pub collection: String,
    /// Aggregation pipeline as a JSON array of stages.
    pub pipeline: String,
    /// Maximum number of documents to return.
    pub limit: u32,
    /// Number of documents to skip.
    pub skip: u64,
    /// Overall deadline for the operation.
    pub timeout: Duration,
    /// Token used to cancel the operation.
    pub cancel: Option<CancellationToken>,
    /// When set, write stages such as `$out` and `$merge` must be rejected.
    pub read_only: bool,
}

/// One document rendered in both canonical (typed Extended JSON) and relaxed display form.
#[derive(Clone, PartialEq, Eq)]
pub struct DocumentRow {
    /// Canonical Extended JSON.
    pub canonical: String,
    /// Relaxed Extended JSON.
    pub relaxed: String,
    /// `_id` value in Extended JSON, when present.
    pub id: Option<String>,
}

impl fmt::Debug for DocumentRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DocumentRow")
            .field("canonical_bytes", &self.canonical.len())
            .field("relaxed_bytes", &self.relaxed.len())
            .field("has_id", &self.id.is_some())
            .finish()
    }
}

/// One page of query result documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentPage {
    /// Documents in the page.
    pub documents: Vec<DocumentRow>,
    /// Whether more documents exist beyond this page.
    pub has_more: bool,
    /// Total matching document count, when known.
    pub total: Option<u64>,
    /// Whether `total` is an estimate rather than an exact count.
    pub total_is_estimate: bool,
    /// Server-reported or client-measured elapsed time in milliseconds.
    pub elapsed_ms: u64,
}

/// Document database browsing and editing capability.
#[async_trait]
pub trait DocumentProvider: Send + Sync + 'static {
    /// Lists databases visible to the connection.
    async fn list_databases(&self) -> CoreResult<Vec<String>>;

    /// Lists collections in `database`.
    async fn list_collections(&self, database: &str) -> CoreResult<Vec<CollectionRef>>;

    /// Lists indexes on `collection` in `database`.
    async fn list_indexes(
        &self,
        database: &str,
        collection: &str,
    ) -> CoreResult<Vec<CollectionIndexInfo>>;

    /// Runs a paginated `find` query.
    async fn find_documents(&self, request: DocumentFindRequest) -> CoreResult<DocumentPage>;

    /// Runs a paginated aggregation pipeline.
    async fn aggregate(&self, request: DocumentAggregateRequest) -> CoreResult<DocumentPage>;

    /// Inserts a document and returns its canonical `_id` value.
    async fn insert_document(
        &self,
        database: &str,
        collection: &str,
        doc_json: &str,
    ) -> CoreResult<String>;

    /// Replaces the document with `id_ejson` in `collection`.
    async fn replace_document(
        &self,
        database: &str,
        collection: &str,
        id_ejson: &str,
        doc_json: &str,
    ) -> CoreResult<()>;

    /// Deletes the document with `id_ejson`; returns whether a document was removed.
    async fn delete_document(
        &self,
        database: &str,
        collection: &str,
        id_ejson: &str,
    ) -> CoreResult<bool>;
}

/// Detects whether an aggregation pipeline contains a write stage (`$out` or `$merge`).
///
/// The pipeline must be a JSON array where every stage is an object with exactly one key. Any
/// malformed input returns [`CoreError::Query`] so callers fail closed and block execution.
/// Nested stages in `$facet`, `$lookup.pipeline` and `$unionWith.pipeline` are inspected
/// recursively.
pub fn pipeline_is_write(pipeline_json: &str) -> CoreResult<bool> {
    let value: Value = serde_json::from_str(pipeline_json)
        .map_err(|error| CoreError::Query(format!("Invalid aggregation pipeline JSON: {error}")))?;
    pipeline_value_is_write(&value)
}

fn pipeline_value_is_write(value: &Value) -> CoreResult<bool> {
    let stages = value.as_array().ok_or_else(|| {
        CoreError::Query("Aggregation pipeline must be a JSON array of stages".to_string())
    })?;
    for (index, stage) in stages.iter().enumerate() {
        let object = stage.as_object().ok_or_else(|| {
            CoreError::Query(format!(
                "Aggregation pipeline stage {index} must be a JSON object"
            ))
        })?;
        if object.len() != 1 {
            return Err(CoreError::Query(format!(
                "Aggregation pipeline stage {index} must contain exactly one key"
            )));
        }
        let Some((name, argument)) = object.iter().next() else {
            continue;
        };
        match name.as_str() {
            "$out" | "$merge" => return Ok(true),
            "$facet" => {
                let facets = argument.as_object().ok_or_else(|| {
                    CoreError::Query(format!(
                        "Aggregation pipeline stage {index} ($facet) must be a JSON object"
                    ))
                })?;
                for sub_pipeline in facets.values() {
                    if pipeline_value_is_write(sub_pipeline)? {
                        return Ok(true);
                    }
                }
            }
            "$lookup" => {
                let lookup = argument.as_object().ok_or_else(|| {
                    CoreError::Query(format!(
                        "Aggregation pipeline stage {index} ($lookup) must be a JSON object"
                    ))
                })?;
                if let Some(sub_pipeline) = lookup.get("pipeline")
                    && pipeline_value_is_write(sub_pipeline)?
                {
                    return Ok(true);
                }
            }
            "$unionWith" => match argument {
                Value::String(_) => {}
                Value::Object(union) => {
                    if let Some(sub_pipeline) = union.get("pipeline")
                        && pipeline_value_is_write(sub_pipeline)?
                    {
                        return Ok(true);
                    }
                }
                _ => {
                    return Err(CoreError::Query(format!(
                        "Aggregation pipeline stage {index} ($unionWith) must be a string or object"
                    )));
                }
            },
            _ => {}
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_top_level_out_and_merge_stages() {
        assert!(pipeline_is_write(r#"[{"$out":"archive"}]"#).unwrap());
        assert!(pipeline_is_write(r#"[{"$merge":"archive"}]"#).unwrap());
        assert!(pipeline_is_write(r#"[{"$merge":{"into":"archive"}}]"#).unwrap());
        assert!(pipeline_is_write(r#"[{"$match":{"a":1}},{"$out":"archive"}]"#).unwrap());
    }

    #[test]
    fn detects_writes_nested_in_facet_lookup_and_union_with() {
        assert!(
            pipeline_is_write(r#"[{"$facet":{"ok":[{"$match":{"x":1}}],"bad":[{"$out":"x"}]}}]"#)
                .unwrap()
        );
        assert!(
            pipeline_is_write(
                r#"[{"$lookup":{"from":"other","pipeline":[{"$merge":"x"}],"as":"rows"}}]"#
            )
            .unwrap()
        );
        assert!(
            pipeline_is_write(r#"[{"$unionWith":{"coll":"other","pipeline":[{"$out":"x"}]}}]"#)
                .unwrap()
        );
        assert!(
            !pipeline_is_write(
                r#"[{"$lookup":{"from":"other","pipeline":[{"$match":{"x":1}}],"as":"rows"}},{"$unionWith":"other"},{"$facet":{"ok":[{"$count":"n"}]}}]"#
            )
            .unwrap()
        );
    }

    #[test]
    fn ignores_merge_objects_and_out_strings_in_values() {
        assert!(!pipeline_is_write(r#"[{"$mergeObjects":{"a":"$x"}}]"#).unwrap());
        assert!(!pipeline_is_write(r#"[{"$match":{"note":"$out"}}]"#).unwrap());
        assert!(!pipeline_is_write(r#"[{"$project":{"x":"$merge","y":"$out"}}]"#).unwrap());
        assert!(!pipeline_is_write(r#"[{"$group":{"_id":"$merge"}}]"#).unwrap());
        assert!(!pipeline_is_write("[]").unwrap());
    }

    #[test]
    fn rejects_malformed_pipelines() {
        for malformed in [
            "not json",
            "{}",
            r#"{"$out":"archive"}"#,
            r#""[]""#,
            "[1]",
            "[{}]",
            r#"[{"$match":{},"$limit":1}]"#,
            r#"[{"$facet":{"bad":{"$out":"x"}}}]"#,
            r#"[{"$facet":{"bad":[{"$match":{},"$limit":1}]}}]"#,
            r#"[{"$lookup":{"pipeline":"not-array"}}]"#,
            r#"[{"$lookup":"not-object"}]"#,
            r#"[{"$unionWith":{"pipeline":{}}}]"#,
            r#"[{"$unionWith":42}]"#,
        ] {
            let error = pipeline_is_write(malformed)
                .expect_err(&format!("malformed pipeline must be rejected: {malformed}"));
            assert!(
                matches!(error, CoreError::Query(_)),
                "expected query error for {malformed}, got {error:?}"
            );
        }
    }

    #[test]
    fn document_row_debug_does_not_print_contents() {
        let row = DocumentRow {
            canonical: r#"{"secret":"hunter2"}"#.to_string(),
            relaxed: r#"{"secret":"hunter2"}"#.to_string(),
            id: Some(r#"{"$oid":"secret-id"}"#.to_string()),
        };
        let debug = format!("{row:?}");
        assert!(!debug.contains("hunter2"));
        assert!(!debug.contains("secret-id"));
        assert!(debug.contains("canonical_bytes"));
        assert!(debug.contains("has_id: true"));
    }

    #[test]
    fn document_row_equality_and_clone_preserve_values() {
        let row = DocumentRow {
            canonical: "{}".to_string(),
            relaxed: "{}".to_string(),
            id: None,
        };
        assert_eq!(row.clone(), row);
    }
}
