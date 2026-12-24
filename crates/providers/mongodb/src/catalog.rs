//! MongoDB catalog browsing: databases, collections, count estimates and indexes.

use std::time::Duration;

use futures_util::{StreamExt, TryStreamExt, stream};
use kestrel_core::{CollectionIndexInfo, CollectionRef, CollectionType, CoreError, CoreResult};
use mongodb::Client;
use mongodb::bson::{Bson, Document, doc};

use crate::{ejson, error};

const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const ESTIMATE_TIMEOUT: Duration = Duration::from_secs(2);
const ESTIMATE_CONCURRENCY: usize = 8;

/// Lists databases visible to the connection.
///
/// Users scoped to a single database get an Unauthorized (code 13) response to `listDatabases`;
/// when the profile has a default database we fall back to that single name instead of failing.
pub(crate) async fn list_databases(
    client: &Client,
    profile_database: Option<&str>,
) -> CoreResult<Vec<String>> {
    let client = client.clone();
    let fallback = profile_database
        .map(str::trim)
        .filter(|database| !database.is_empty())
        .map(ToOwned::to_owned);
    crate::spawn_driver(move || async move {
        match client
            .list_database_names()
            .authorized_databases(true)
            .await
        {
            Ok(databases) => Ok(databases),
            Err(error) if error::server_code(&error) == Some(13) => match fallback {
                Some(database) => Ok(vec![database]),
                None => Err(error::map_error(error)),
            },
            Err(error) => Err(error::map_error(error)),
        }
    })
    .await
}

/// Lists collections in `database`, including document count estimates for regular collections.
pub(crate) async fn list_collections(
    client: &Client,
    database: &str,
) -> CoreResult<Vec<CollectionRef>> {
    let client = client.clone();
    let database = database.to_string();
    crate::spawn_driver(move || async move { list_collections_inner(&client, &database).await })
        .await
}

async fn list_collections_inner(client: &Client, database: &str) -> CoreResult<Vec<CollectionRef>> {
    let db = client.database(database);
    let mut cursor = db
        .run_cursor_command(doc! {
            "listCollections": 1,
            "nameOnly": true,
            "authorizedCollections": true,
        })
        .max_time(CATALOG_TIMEOUT)
        .await
        .map_err(error::map_error)?;

    let mut collections = Vec::new();
    while let Some(document) = cursor.try_next().await.map_err(error::map_error)? {
        let Some(name) = document
            .get("name")
            .and_then(Bson::as_str)
            .map(ToOwned::to_owned)
        else {
            return Err(CoreError::Query(
                "listCollections response is missing a collection name".to_string(),
            ));
        };
        let kind = document
            .get("type")
            .and_then(Bson::as_str)
            .unwrap_or("collection");
        collections.push(CollectionRef {
            name,
            collection_type: map_collection_type(kind),
            doc_count_estimate: None,
        });
    }

    let targets: Vec<(usize, String)> = collections
        .iter()
        .enumerate()
        .filter(|(_, collection)| matches!(collection.collection_type, CollectionType::Collection))
        .map(|(index, collection)| (index, collection.name.clone()))
        .collect();

    let pending = targets.into_iter().map(|(index, name)| {
        let client = client.clone();
        let database = database.to_string();
        async move {
            let count = client
                .database(&database)
                .collection::<Document>(&name)
                .estimated_document_count()
                .max_time(ESTIMATE_TIMEOUT)
                .await
                .ok();
            (index, count)
        }
    });
    let estimates: Vec<(usize, Option<u64>)> = stream::iter(pending)
        .buffer_unordered(ESTIMATE_CONCURRENCY)
        .collect()
        .await;
    for (index, count) in estimates {
        collections[index].doc_count_estimate = count;
    }

    Ok(collections)
}

fn map_collection_type(kind: &str) -> CollectionType {
    match kind {
        "collection" => CollectionType::Collection,
        "view" => CollectionType::View,
        "timeseries" => CollectionType::TimeSeries,
        other => CollectionType::Other(other.to_string()),
    }
}

/// Lists indexes on a collection, preserving index key order and partial filter EJSON.
pub(crate) async fn list_indexes(
    client: &Client,
    database: &str,
    collection: &str,
) -> CoreResult<Vec<CollectionIndexInfo>> {
    let client = client.clone();
    let database = database.to_string();
    let collection = collection.to_string();
    crate::spawn_driver(
        move || async move { list_indexes_inner(&client, &database, &collection).await },
    )
    .await
}

async fn list_indexes_inner(
    client: &Client,
    database: &str,
    collection: &str,
) -> CoreResult<Vec<CollectionIndexInfo>> {
    let mut cursor = client
        .database(database)
        .collection::<Document>(collection)
        .list_indexes()
        .max_time(CATALOG_TIMEOUT)
        .await
        .map_err(error::map_error)?;

    let mut indexes = Vec::new();
    while let Some(model) = cursor.try_next().await.map_err(error::map_error)? {
        let options = model.options.as_ref();
        let keys: Vec<(String, String)> = model
            .keys
            .iter()
            .map(|(field, direction)| (field.clone(), index_direction(direction)))
            .collect();
        let name = options
            .and_then(|options| options.name.clone())
            .unwrap_or_else(|| {
                let parts: Vec<String> = keys
                    .iter()
                    .map(|(field, direction)| format!("{field}_{direction}"))
                    .collect();
                if parts.is_empty() {
                    "_id_".to_string()
                } else {
                    parts.join("_")
                }
            });
        let ttl_seconds = options
            .and_then(|options| options.expire_after)
            .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX));
        let partial_filter_ejson =
            match options.and_then(|options| options.partial_filter_expression.as_ref()) {
                Some(filter) => Some(ejson::canonical_extjson(Bson::Document(filter.clone()))?),
                None => None,
            };
        indexes.push(CollectionIndexInfo {
            name,
            keys,
            unique: options.and_then(|options| options.unique).unwrap_or(false),
            sparse: options.and_then(|options| options.sparse).unwrap_or(false),
            ttl_seconds,
            partial_filter_ejson,
        });
    }
    Ok(indexes)
}

fn index_direction(direction: &Bson) -> String {
    match direction {
        Bson::Int32(value) => value.to_string(),
        Bson::Int64(value) => value.to_string(),
        Bson::Double(value) => {
            if value.fract() == 0.0 {
                (*value as i64).to_string()
            } else {
                value.to_string()
            }
        }
        Bson::String(value) => value.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collection_types_map_to_core_variants() {
        assert_eq!(
            map_collection_type("collection"),
            CollectionType::Collection
        );
        assert_eq!(map_collection_type("view"), CollectionType::View);
        assert_eq!(
            map_collection_type("timeseries"),
            CollectionType::TimeSeries
        );
        assert_eq!(
            map_collection_type("custom"),
            CollectionType::Other("custom".to_string())
        );
    }

    #[test]
    fn index_directions_format_numbers_and_strings() {
        assert_eq!(index_direction(&Bson::Int32(1)), "1");
        assert_eq!(index_direction(&Bson::Int64(-1)), "-1");
        assert_eq!(index_direction(&Bson::Double(1.0)), "1");
        assert_eq!(index_direction(&Bson::String("text".to_string())), "text");
        assert_eq!(
            index_direction(&Bson::String("hashed".to_string())),
            "hashed"
        );
    }
}
