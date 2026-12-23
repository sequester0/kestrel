//! MongoDB document query, aggregation and CRUD operations.
//!
//! Every driver operation runs on a spawned Tokio task. Cancellation and request deadlines use
//! `tokio::select!` over the join handle instead of dropping the driver future, which avoids the
//! driver bug tracked as RUST-937. Inside the task the cancellation token is checked between
//! cursor reads and every find/aggregate/count command carries a server-side `max_time` bound.

use std::future::Future;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::TryStreamExt;
use kestrel_core::{
    CancellationToken, CoreError, CoreResult, DocumentAggregateRequest, DocumentFindRequest,
    DocumentPage, DocumentProvider, ensure_writable, pipeline_is_write,
};
use mongodb::Client;
use mongodb::bson::{Bson, Document, doc};

use crate::{MongoDbProvider, catalog, ejson, error};

const MAX_LIMIT: u32 = 1000;
const COUNT_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs `operation` on a spawned task and races it against cancellation and `timeout`.
///
/// The spawned task is never aborted: on cancellation or timeout the join handle is dropped and
/// the operation winds down on its own (bounded by the server-side `max_time` set by the caller).
async fn run_cancellable<T, F, Fut>(
    cancel: Option<CancellationToken>,
    timeout: Duration,
    operation: F,
) -> CoreResult<T>
where
    T: Send + 'static,
    F: FnOnce(CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = CoreResult<T>> + Send + 'static,
{
    let token = cancel.unwrap_or_default();
    let task_token = token.clone();
    let mut handle = tokio::spawn(operation(task_token));
    tokio::select! {
        joined = &mut handle => match joined {
            Ok(result) => result,
            Err(join_error) => Err(CoreError::Internal(format!(
                "MongoDB operation task failed: {join_error}"
            ))),
        },
        _ = token.cancelled() => Err(CoreError::Cancelled),
        _ = tokio::time::sleep(timeout) => Err(CoreError::Timeout),
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[async_trait]
impl DocumentProvider for MongoDbProvider {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        catalog::list_databases(&self.client, self.profile_database.as_deref()).await
    }

    async fn list_collections(
        &self,
        database: &str,
    ) -> CoreResult<Vec<kestrel_core::CollectionRef>> {
        catalog::list_collections(&self.client, database).await
    }

    async fn list_indexes(
        &self,
        database: &str,
        collection: &str,
    ) -> CoreResult<Vec<kestrel_core::CollectionIndexInfo>> {
        catalog::list_indexes(&self.client, database, collection).await
    }

    async fn find_documents(&self, request: DocumentFindRequest) -> CoreResult<DocumentPage> {
        let filter = ejson::parse_filter(request.filter.as_deref().unwrap_or(""))?;
        let sort = ejson::parse_optional_document(request.sort.as_deref())?;
        let projection = ejson::parse_optional_document(request.projection.as_deref())?;
        let mut request = request;
        let cancel = request.cancel.take();
        let timeout = request.timeout;
        let client = self.client.clone();
        run_cancellable(cancel, timeout, move |task_cancel| async move {
            find_documents_inner(client, request, filter, sort, projection, task_cancel).await
        })
        .await
    }

    async fn aggregate(&self, request: DocumentAggregateRequest) -> CoreResult<DocumentPage> {
        let is_write = pipeline_is_write(&request.pipeline)?;
        if is_write {
            ensure_writable(self.read_only || request.read_only)?;
        }

        let stages = ejson::parse_pipeline(&request.pipeline)?;
        if stages.iter().any(stage_contains_change_stream) {
            return Err(CoreError::Query(
                "MongoDB change streams are not supported".to_string(),
            ));
        }

        let started = Instant::now();
        let limit = request.limit.min(MAX_LIMIT);
        let skip = request.skip;
        let timeout = request.timeout;
        let cancel = request.cancel.clone();
        let client = self.client.clone();
        let database = request.database;
        let collection = request.collection;
        let mut pipeline = stages;
        if !is_write {
            if skip > 0 {
                pipeline.push(doc! {
                    "$skip": i64::try_from(skip).unwrap_or(i64::MAX),
                });
            }
            pipeline.push(doc! { "$limit": i64::from(limit) + 1 });
        }

        run_cancellable(cancel, timeout, move |task_cancel| async move {
            if task_cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let collection = client
                .database(&database)
                .collection::<Document>(&collection);
            let mut cursor = collection
                .aggregate(pipeline)
                .max_time(timeout)
                .await
                .map_err(error::map_error)?;

            let mut documents = Vec::new();
            loop {
                if task_cancel.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                match cursor.try_next().await.map_err(error::map_error)? {
                    Some(document) => {
                        if !is_write {
                            documents.push(document);
                        }
                    }
                    None => break,
                }
            }

            if is_write {
                return Ok(DocumentPage {
                    documents: Vec::new(),
                    has_more: false,
                    total: None,
                    total_is_estimate: false,
                    elapsed_ms: elapsed_ms(started),
                });
            }

            let has_more = documents.len() > limit as usize;
            if has_more {
                documents.truncate(limit as usize);
            }
            let documents = documents
                .into_iter()
                .map(ejson::document_row)
                .collect::<CoreResult<Vec<_>>>()?;
            Ok(DocumentPage {
                documents,
                has_more,
                total: None,
                total_is_estimate: false,
                elapsed_ms: elapsed_ms(started),
            })
        })
        .await
    }

    async fn insert_document(
        &self,
        database: &str,
        collection: &str,
        doc_json: &str,
    ) -> CoreResult<String> {
        ensure_writable(self.read_only)?;
        let document = ejson::parse_document(doc_json)?;
        let client = self.client.clone();
        let database = database.to_string();
        let collection = collection.to_string();
        let result = crate::spawn_driver(move || async move {
            client
                .database(&database)
                .collection::<Document>(&collection)
                .insert_one(document)
                .await
                .map_err(error::map_error)
        })
        .await?;
        ejson::canonical_extjson(result.inserted_id)
    }

    async fn replace_document(
        &self,
        database: &str,
        collection: &str,
        id_ejson: &str,
        doc_json: &str,
    ) -> CoreResult<()> {
        ensure_writable(self.read_only)?;
        let id_bson = ejson::parse_value(id_ejson)?;
        let mut document = ejson::parse_document(doc_json)?;
        match document.get("_id") {
            Some(existing) if existing != &id_bson => {
                return Err(CoreError::Query(
                    "replacement document _id does not match the requested document _id"
                        .to_string(),
                ));
            }
            Some(_) => {}
            None => {
                document.insert("_id", id_bson.clone());
            }
        }
        let filter = doc! { "_id": { "$eq": id_bson } };
        let client = self.client.clone();
        let database = database.to_string();
        let collection = collection.to_string();
        let result = crate::spawn_driver(move || async move {
            client
                .database(&database)
                .collection::<Document>(&collection)
                .replace_one(filter, document)
                .await
                .map_err(error::map_error)
        })
        .await?;
        if result.matched_count == 0 {
            return Err(CoreError::Query(
                "no document matched the replacement filter".to_string(),
            ));
        }
        Ok(())
    }

    async fn delete_document(
        &self,
        database: &str,
        collection: &str,
        id_ejson: &str,
    ) -> CoreResult<bool> {
        ensure_writable(self.read_only)?;
        let id_bson = ejson::parse_value(id_ejson)?;
        let filter = doc! { "_id": { "$eq": id_bson } };
        let client = self.client.clone();
        let database = database.to_string();
        let collection = collection.to_string();
        let result = crate::spawn_driver(move || async move {
            client
                .database(&database)
                .collection::<Document>(&collection)
                .delete_one(filter)
                .await
                .map_err(error::map_error)
        })
        .await?;
        Ok(result.deleted_count > 0)
    }
}

async fn find_documents_inner(
    client: Client,
    request: DocumentFindRequest,
    filter: Document,
    sort: Option<Document>,
    projection: Option<Document>,
    task_cancel: CancellationToken,
) -> CoreResult<DocumentPage> {
    let started = Instant::now();
    if task_cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    let limit = request.limit.min(MAX_LIMIT);
    let collection = client
        .database(&request.database)
        .collection::<Document>(&request.collection);
    let mut find = collection
        .find(filter.clone())
        .limit(i64::from(limit) + 1)
        .max_time(request.timeout);
    if request.skip > 0 {
        find = find.skip(request.skip);
    }
    if let Some(sort) = sort.filter(|sort| !sort.is_empty()) {
        find = find.sort(sort);
    }
    if let Some(projection) = projection.filter(|projection| !projection.is_empty()) {
        find = find.projection(projection);
    }

    let mut cursor = find.await.map_err(error::map_error)?;
    let mut documents = Vec::new();
    loop {
        if task_cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        match cursor.try_next().await.map_err(error::map_error)? {
            Some(document) => documents.push(document),
            None => break,
        }
    }

    let has_more = documents.len() > limit as usize;
    if has_more {
        documents.truncate(limit as usize);
    }

    if task_cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    let (total, total_is_estimate) = if filter.is_empty() {
        let total = collection
            .estimated_document_count()
            .max_time(COUNT_TIMEOUT)
            .await
            .ok();
        (total, true)
    } else {
        let total = collection
            .count_documents(filter)
            .max_time(COUNT_TIMEOUT)
            .await
            .ok();
        (total, false)
    };

    let documents = documents
        .into_iter()
        .map(ejson::document_row)
        .collect::<CoreResult<Vec<_>>>()?;
    Ok(DocumentPage {
        documents,
        has_more,
        total,
        total_is_estimate,
        elapsed_ms: elapsed_ms(started),
    })
}

fn stage_contains_change_stream(stage: &Document) -> bool {
    let Some((name, argument)) = stage.iter().next() else {
        return false;
    };
    match name.as_str() {
        "$changeStream" => true,
        "$facet" => match argument {
            Bson::Document(facets) => facets.values().any(pipeline_value_contains_change_stream),
            _ => false,
        },
        "$lookup" => match argument {
            Bson::Document(lookup) => lookup
                .get("pipeline")
                .is_some_and(pipeline_value_contains_change_stream),
            _ => false,
        },
        "$unionWith" => match argument {
            Bson::Document(union) => union
                .get("pipeline")
                .is_some_and(pipeline_value_contains_change_stream),
            _ => false,
        },
        _ => false,
    }
}

fn pipeline_value_contains_change_stream(value: &Bson) -> bool {
    match value {
        Bson::Array(stages) => stages.iter().any(|stage| match stage {
            Bson::Document(stage) => stage_contains_change_stream(stage),
            _ => false,
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use kestrel_core::{
        AuthMethod, ConnectionProfile, ConnectionProvider, Environment, InMemorySecretStore,
        SecretKey, SecretStore, ServiceKind,
    };
    use uuid::Uuid;

    use super::*;
    use crate::connect;

    async fn offline_provider(read_only: bool) -> Arc<MongoDbProvider> {
        let secret_key = SecretKey::for_profile(Uuid::new_v4());
        let mut profile = ConnectionProfile::new(
            "mongo",
            ServiceKind::MongoDb,
            Environment::Dev,
            "mongodb://127.0.0.1:1/app",
            AuthMethod::Credentials {
                username: "app".to_string(),
                secret_key: secret_key.clone(),
            },
        );
        profile.read_only = read_only;
        let store = InMemorySecretStore::new();
        store.set(&secret_key, "s3cret").unwrap();
        connect::connect(&profile, &store)
            .await
            .expect("offline client")
    }

    #[tokio::test]
    async fn run_cancellable_detaches_work_on_cancel_and_timeout() {
        let flag = Arc::new(AtomicBool::new(false));
        let operation_flag = flag.clone();
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel_task.cancel();
        });
        let result = run_cancellable(Some(cancel), Duration::from_secs(5), move |_| async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            operation_flag.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(matches!(result, Err(CoreError::Cancelled)), "{result:?}");

        let timeout_flag = Arc::new(AtomicBool::new(false));
        let operation_flag = timeout_flag.clone();
        let result = run_cancellable(None, Duration::from_millis(10), move |_| async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            operation_flag.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;
        assert!(matches!(result, Err(CoreError::Timeout)), "{result:?}");

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(flag.load(Ordering::SeqCst), "cancelled task should finish");
        assert!(
            timeout_flag.load(Ordering::SeqCst),
            "timed-out task should finish"
        );
    }

    #[tokio::test]
    async fn read_only_guard_runs_before_parsing_and_io() {
        let provider = offline_provider(true).await;
        assert!(provider.read_only());
        let document = provider.clone().as_document().expect("document capability");

        let error = document
            .insert_document("shop", "orders", "not json at all")
            .await
            .expect_err("read-only insert");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );

        let error = document
            .replace_document("shop", "orders", "not json", "not json")
            .await
            .expect_err("read-only replace");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );

        let error = document
            .delete_document("shop", "orders", "not json")
            .await
            .expect_err("read-only delete");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );

        let error = document
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$out":"archive"}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: Duration::from_millis(100),
                cancel: None,
                read_only: false,
            })
            .await
            .expect_err("read-only write pipeline");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn aggregate_request_read_only_blocks_write_pipeline_on_writable_connection() {
        let provider = offline_provider(false).await;
        let document = provider.clone().as_document().expect("document capability");
        let error = document
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$merge":{"into":"archive"}}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: Duration::from_millis(100),
                cancel: None,
                read_only: true,
            })
            .await
            .expect_err("request read-only write pipeline");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn malformed_filter_and_change_stream_fail_before_any_network_attempt() {
        let provider = offline_provider(false).await;
        let document = provider.clone().as_document().expect("document capability");

        let error = document
            .find_documents(DocumentFindRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                filter: Some(r#"{"_id": ObjectId("507f1f77bcf86cd799439011")}"#.to_string()),
                sort: None,
                projection: None,
                limit: 10,
                skip: 0,
                timeout: Duration::from_millis(100),
                cancel: None,
                read_only: false,
            })
            .await
            .expect_err("shell syntax filter");
        assert!(matches!(error, CoreError::Query(_)), "{error:?}");
        assert!(error.to_string().contains("Extended JSON"));

        let error = document
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$changeStream":{}}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: Duration::from_millis(100),
                cancel: None,
                read_only: false,
            })
            .await
            .expect_err("change stream rejected");
        assert!(matches!(error, CoreError::Query(_)), "{error:?}");
        assert!(error.to_string().contains("change streams"));

        let error = document
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$match":{},"$limit":1}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: Duration::from_millis(100),
                cancel: None,
                read_only: false,
            })
            .await
            .expect_err("malformed stage rejected");
        assert!(matches!(error, CoreError::Query(_)), "{error:?}");
    }
}
