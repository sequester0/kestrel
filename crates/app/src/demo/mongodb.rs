//! Demo MongoDB dataset and provider factory.
//!
//! The demo serves two in-memory databases (`shop` and `analytics`) with realistic BSON types
//! (ObjectId, DateTime, Int32, Int64, Double/Decimal128, UUID binary, nested documents and
//! arrays), a view, indexes, query filtering/sorting/projection, a safe aggregation subset and
//! document CRUD. Unsupported operators and stages return [`CoreError::Unsupported`] instead of
//! approximating results.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use async_trait::async_trait;
use kestrel_core::{
    AuthMethod, CollectionIndexInfo, CollectionRef, CollectionType, ConnectionProfile,
    ConnectionProvider, CoreError, CoreResult, DocumentAggregateRequest, DocumentFindRequest,
    DocumentPage, DocumentProvider, Environment, ProviderFactory, SecretKey, SecretStore,
    ServiceKind, TlsMode, ensure_writable, pipeline_is_write,
};
use kestrel_provider_mongodb::ejson::{self, Bson, Document, ObjectId, doc};
use uuid::Uuid;

type DemoDatabases = BTreeMap<String, BTreeMap<String, DemoCollection>>;

/// One in-memory collection with its documents, indexes and collection kind.
#[derive(Debug, Clone)]
struct DemoCollection {
    collection_type: CollectionType,
    documents: Vec<Document>,
    indexes: Vec<CollectionIndexInfo>,
}

impl DemoCollection {
    fn new_collection() -> Self {
        Self {
            collection_type: CollectionType::Collection,
            documents: Vec::new(),
            indexes: vec![id_index()],
        }
    }

    fn collection(documents: Vec<Document>, indexes: Vec<CollectionIndexInfo>) -> Self {
        Self {
            collection_type: CollectionType::Collection,
            documents,
            indexes,
        }
    }

    fn view(documents: Vec<Document>) -> Self {
        Self {
            collection_type: CollectionType::View,
            documents,
            indexes: Vec::new(),
        }
    }
}

/// In-memory demo MongoDB connection.
struct DemoMongoDbConnection {
    id: Uuid,
    read_only: bool,
    state: Arc<RwLock<DemoDatabases>>,
}

impl DemoMongoDbConnection {
    fn new(id: Uuid, read_only: bool) -> Self {
        Self {
            id,
            read_only,
            state: Arc::new(RwLock::new(seed_state())),
        }
    }
}

fn read_state(state: &RwLock<DemoDatabases>) -> RwLockReadGuard<'_, DemoDatabases> {
    state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_state(state: &RwLock<DemoDatabases>) -> RwLockWriteGuard<'_, DemoDatabases> {
    state
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn with_id_first(document: Document, id: Bson) -> Document {
    let mut with_id = Document::new();
    with_id.insert("_id", id);
    for (key, value) in document {
        with_id.insert(key, value);
    }
    with_id
}

fn id_index() -> CollectionIndexInfo {
    CollectionIndexInfo {
        name: "_id_".to_string(),
        keys: vec![("_id".to_string(), "1".to_string())],
        unique: true,
        sparse: false,
        ttl_seconds: None,
        partial_filter_ejson: None,
    }
}

fn index(
    name: &str,
    keys: &[(&str, &str)],
    unique: bool,
    sparse: bool,
    ttl_seconds: Option<i64>,
    partial_filter_ejson: Option<&str>,
) -> CollectionIndexInfo {
    CollectionIndexInfo {
        name: name.to_string(),
        keys: keys
            .iter()
            .map(|(field, direction)| ((*field).to_string(), (*direction).to_string()))
            .collect(),
        unique,
        sparse,
        ttl_seconds,
        partial_filter_ejson: partial_filter_ejson.map(str::to_string),
    }
}

fn demo_oid(value: u128) -> Bson {
    let hex = format!("{:024x}", 0x64b0_0000_0000_0000_0000_0000_u128 + value);
    Bson::ObjectId(ObjectId::parse_str(hex).expect("valid demo ObjectId"))
}

fn demo_datetime(millis: i64) -> Bson {
    ejson::parse_value(&format!(r#"{{"$date":{{"$numberLong":"{millis}"}}}}"#))
        .expect("valid demo DateTime")
}

fn demo_decimal(value: &str) -> Bson {
    ejson::parse_value(&format!(r#"{{"$numberDecimal":"{value}"}}"#))
        .expect("valid demo Decimal128")
}

fn demo_uuid(value: u32) -> Bson {
    ejson::parse_value(&format!(
        r#"{{"$uuid":"9c5b94b1-35ad-49bb-b118-8e8fc34c2a{:02x}"}}"#,
        value % 0x100
    ))
    .expect("valid demo UUID")
}

fn strings(values: &[&str]) -> Bson {
    Bson::Array(
        values
            .iter()
            .map(|value| Bson::String((*value).to_string()))
            .collect(),
    )
}

fn seed_state() -> DemoDatabases {
    let mut databases = BTreeMap::new();
    databases.insert("shop".to_string(), seed_shop());
    databases.insert("analytics".to_string(), seed_analytics());
    databases
}

fn seed_shop() -> BTreeMap<String, DemoCollection> {
    let base_millis = 1_762_000_000_000_i64;
    let mut collections = BTreeMap::new();

    let customer_specs = [
        (
            "Ayla",
            "Demir",
            "ayla@shop.test",
            "gold",
            "Istanbul",
            "TR",
            &["vip", "wholesale"][..],
            "15250.75",
            9_007_199_254_740_993_i64,
        ),
        (
            "Bora",
            "Kaya",
            "bora@shop.test",
            "silver",
            "Ankara",
            "TR",
            &["newsletter"][..],
            "2480.00",
            12_500_i64,
        ),
        (
            "Ceren",
            "Yilmaz",
            "ceren@shop.test",
            "gold",
            "Izmir",
            "TR",
            &["vip", "early-access"][..],
            "9875.40",
            44_000_i64,
        ),
        (
            "Deniz",
            "Arslan",
            "deniz@shop.test",
            "bronze",
            "Bursa",
            "TR",
            &["newsletter"][..],
            "310.25",
            1_200_i64,
        ),
        (
            "Emre",
            "Celik",
            "emre@shop.test",
            "silver",
            "Istanbul",
            "TR",
            &["vip"][..],
            "5120.10",
            23_750_i64,
        ),
        (
            "Funda",
            "Aydin",
            "funda@shop.test",
            "gold",
            "Antalya",
            "TR",
            &["wholesale"][..],
            "22300.00",
            120_000_i64,
        ),
        (
            "Gizem",
            "Ozturk",
            "gizem@shop.test",
            "bronze",
            "Adana",
            "TR",
            &["newsletter", "mobile"][..],
            "540.60",
            3_300_i64,
        ),
        (
            "Harun",
            "Sahin",
            "harun@shop.test",
            "silver",
            "Izmir",
            "TR",
            &["vip"][..],
            "7310.95",
            36_500_i64,
        ),
    ];

    let mut customers = Vec::new();
    for (index, (first, last, email, tier, city, country, tags, value, points)) in
        customer_specs.iter().enumerate()
    {
        let id = index as u128 + 1;
        customers.push(doc! {
            "_id": demo_oid(id),
            "name": format!("{first} {last}"),
            "email": email,
            "tier": tier,
            "lifetime_value": demo_decimal(value),
            "loyalty_points": Bson::Int64(*points),
            "external_id": demo_uuid(id as u32),
            "created_at": demo_datetime(base_millis + id as i64 * 3_600_000),
            "address": doc! {
                "city": city,
                "country": country,
                "postal_code": format!("34{:03}", 100 + index),
            },
            "tags": strings(tags),
        });
    }

    let customer_indexes = vec![
        id_index(),
        index("email_1", &[("email", "1")], true, false, None, None),
        index(
            "tier_1_loyalty_points_-1",
            &[("tier", "1"), ("loyalty_points", "-1")],
            false,
            false,
            None,
            None,
        ),
        index(
            "gold_customers_1",
            &[("address.country", "1")],
            false,
            true,
            None,
            Some(r#"{"tier":"gold"}"#),
        ),
    ];
    collections.insert(
        "customers".to_string(),
        DemoCollection::collection(customers, customer_indexes),
    );

    let statuses = ["paid", "pending", "shipped", "cancelled"];
    let mut orders = Vec::new();
    for index in 0..12_u32 {
        let status = statuses[index as usize % statuses.len()];
        let customer_id = u128::from(1 + index % 5);
        let item_count = 1 + (index % 3) as i32;
        let total = format!("{}.{}", 120 + index * 37, (index * 13) % 100);
        let mut order = doc! {
            "_id": demo_oid(100 + u128::from(index)),
            "customer_id": demo_oid(customer_id),
            "status": status,
            "total": demo_decimal(&total),
            "item_count": Bson::Int32(item_count),
            "created_at": demo_datetime(base_millis + 86_400_000 + i64::from(index) * 5_400_000),
            "items": Bson::Array(vec![
                Bson::Document(doc! {
                    "sku": format!("SKU-{:03}", 100 + index),
                    "qty": Bson::Int32(item_count),
                    "price": demo_decimal("49.90"),
                }),
                Bson::Document(doc! {
                    "sku": format!("SKU-{:03}", 200 + index),
                    "qty": Bson::Int32(1),
                    "price": demo_decimal("19.95"),
                }),
            ]),
        };
        if index % 2 == 0 {
            order.insert("discount_code", format!("SAVE{:02}", 10 + index));
        }
        if index % 3 == 1 {
            order.insert("shipped_at", demo_datetime(base_millis + 200_000_000));
        }
        orders.push(order);
    }
    let order_indexes = vec![
        id_index(),
        index(
            "customer_id_1_created_at_-1",
            &[("customer_id", "1"), ("created_at", "-1")],
            false,
            false,
            None,
            None,
        ),
        index(
            "status_1",
            &[("status", "1")],
            false,
            false,
            None,
            Some(r#"{"status":{"$eq":"paid"}}"#),
        ),
    ];
    collections.insert(
        "orders".to_string(),
        DemoCollection::collection(orders, order_indexes),
    );

    let product_specs = [
        (
            "SKU-001",
            "Mechanical Keyboard",
            "electronics",
            "129.90",
            42,
            true,
        ),
        (
            "SKU-002",
            "Wireless Mouse",
            "electronics",
            "39.50",
            118,
            true,
        ),
        ("SKU-003", "Desk Lamp", "home", "54.00", 27, true),
        ("SKU-004", "Ceramic Mug", "home", "12.75", 240, true),
        ("SKU-005", "Running Shoes", "apparel", "89.99", 64, true),
        ("SKU-006", "Rain Jacket", "apparel", "149.00", 18, true),
        ("SKU-007", "Backpack", "accessories", "74.25", 53, true),
        (
            "SKU-008",
            "Travel Adapter",
            "electronics",
            "24.90",
            150,
            true,
        ),
        ("SKU-009", "Notebook Set", "stationery", "9.90", 400, true),
        ("SKU-010", "Retro Camera", "electronics", "249.00", 0, false),
    ];
    let mut products = Vec::new();
    for (index, (sku, name, category, price, stock, active)) in product_specs.iter().enumerate() {
        let id = index as u128 + 1;
        products.push(doc! {
            "_id": demo_oid(200 + id),
            "sku": sku,
            "name": name,
            "category": category,
            "price": demo_decimal(price),
            "stock": Bson::Int64(i64::from(*stock)),
            "active": *active,
            "dimensions": doc! {
                "weight_kg": Bson::Double(0.25 + index as f64 * 0.15),
                "width_cm": Bson::Double(10.0 + index as f64 * 2.0),
            },
            "tags": strings(&[category, if *active { "available" } else { "archived" }]),
            "created_at": demo_datetime(base_millis + id as i64 * 7_200_000),
        });
    }
    let product_indexes = vec![
        id_index(),
        index("sku_1", &[("sku", "1")], true, false, None, None),
        index(
            "name_text",
            &[("name", "text"), ("category", "text")],
            false,
            false,
            None,
            None,
        ),
        index(
            "category_1_active_1",
            &[("category", "1"), ("active", "1")],
            false,
            false,
            None,
            Some(r#"{"active":true}"#),
        ),
    ];
    collections.insert(
        "products".to_string(),
        DemoCollection::collection(products, product_indexes),
    );

    collections
}

fn seed_analytics() -> BTreeMap<String, DemoCollection> {
    let base_millis = 1_762_000_000_000_i64;
    let types = ["page_view", "page_view", "purchase", "signup", "search"];
    let paths = ["/", "/products", "/checkout", "/account", "/search"];
    let mut events = Vec::new();
    for index in 0..20_u32 {
        let event_type = types[index as usize % types.len()];
        let path = paths[index as usize % paths.len()];
        let mut properties = doc! {
            "path": path,
            "platform": if index % 2 == 0 { "mobile" } else { "web" },
        };
        if index % 3 == 0 {
            properties.insert("campaign", format!("winter-{}", index % 4 + 1));
        }
        events.push(doc! {
            "_id": demo_oid(1_000 + u128::from(index)),
            "event_type": event_type,
            "session_id": demo_uuid(index),
            "user_id": demo_oid(1 + u128::from(index % 8)),
            "sequence": Bson::Int64(1_000_000_000_000_i64 + i64::from(index)),
            "occurred_at": demo_datetime(base_millis + i64::from(index) * 1_800_000),
            "amount": if event_type == "purchase" {
                demo_decimal(&format!("{}.{}", 20 + index * 11, (index * 7) % 100))
            } else {
                Bson::Null
            },
            "properties": properties,
            "flags": strings(&[event_type, "demo"]),
            "expire_at": demo_datetime(base_millis + 30 * 86_400_000),
        });
    }
    let event_indexes = vec![
        id_index(),
        index(
            "event_type_1_occurred_at_-1",
            &[("event_type", "1"), ("occurred_at", "-1")],
            false,
            false,
            None,
            None,
        ),
        index(
            "expire_at_1",
            &[("expire_at", "1")],
            false,
            true,
            Some(86_400),
            None,
        ),
    ];

    let mut collections = BTreeMap::new();
    collections.insert(
        "events".to_string(),
        DemoCollection::collection(events, event_indexes),
    );

    let mut daily_totals = Vec::new();
    for (index, (day, count, amount)) in [
        ("2026-12-01", 420, "18450.25"),
        ("2026-12-02", 512, "22130.00"),
        ("2026-12-03", 481, "20375.50"),
    ]
    .iter()
    .enumerate()
    {
        daily_totals.push(doc! {
            "_id": format!("daily-{day}"),
            "day": *day,
            "event_count": Bson::Int32(*count),
            "total_amount": demo_decimal(amount),
            "average_amount": Bson::Double(43.92 + index as f64),
        });
    }
    collections.insert(
        "daily_totals".to_string(),
        DemoCollection::view(daily_totals),
    );
    collections
}

#[async_trait]
impl ConnectionProvider for DemoMongoDbConnection {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::MongoDb
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        Ok(())
    }

    fn as_document(self: Arc<Self>) -> Option<Arc<dyn DocumentProvider>> {
        Some(self)
    }
}

#[async_trait]
impl DocumentProvider for DemoMongoDbConnection {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        let state = read_state(&self.state);
        Ok(state.keys().cloned().collect())
    }

    async fn list_collections(&self, database: &str) -> CoreResult<Vec<CollectionRef>> {
        let state = read_state(&self.state);
        let Some(collections) = state.get(database) else {
            return Ok(Vec::new());
        };
        Ok(collections
            .iter()
            .map(|(name, collection)| CollectionRef {
                name: name.clone(),
                collection_type: collection.collection_type.clone(),
                doc_count_estimate: if matches!(
                    collection.collection_type,
                    CollectionType::Collection
                ) {
                    Some(collection.documents.len() as u64)
                } else {
                    None
                },
            })
            .collect())
    }

    async fn list_indexes(
        &self,
        database: &str,
        collection: &str,
    ) -> CoreResult<Vec<CollectionIndexInfo>> {
        let state = read_state(&self.state);
        let Some(collection) = state
            .get(database)
            .and_then(|collections| collections.get(collection))
        else {
            return Err(CoreError::Query(format!(
                "collection `{database}.{collection}` not found"
            )));
        };
        Ok(collection.indexes.clone())
    }

    async fn find_documents(&self, request: DocumentFindRequest) -> CoreResult<DocumentPage> {
        if request
            .cancel
            .as_ref()
            .is_some_and(kestrel_core::CancellationToken::is_cancelled)
        {
            return Err(CoreError::Cancelled);
        }
        let started = Instant::now();
        let filter = ejson::parse_filter(request.filter.as_deref().unwrap_or(""))?;
        let sort = ejson::parse_optional_document(request.sort.as_deref())?;
        let projection = ejson::parse_optional_document(request.projection.as_deref())?;

        let state = read_state(&self.state);
        let documents = state
            .get(&request.database)
            .and_then(|collections| collections.get(&request.collection))
            .map(|collection| collection.documents.as_slice())
            .unwrap_or(&[]);

        let mut matched = Vec::new();
        for document in documents {
            if matches_filter(document, &filter)? {
                matched.push(document.clone());
            }
        }
        let total = Some(matched.len() as u64);
        let total_is_estimate = filter.is_empty();

        if let Some(sort) = sort.as_ref().filter(|sort| !sort.is_empty()) {
            sort_documents(&mut matched, sort)?;
        }
        let skip = usize::try_from(request.skip).unwrap_or(usize::MAX);
        if skip >= matched.len() {
            matched.clear();
        } else {
            matched.drain(..skip);
        }
        if let Some(projection) = projection
            .as_ref()
            .filter(|projection| !projection.is_empty())
        {
            let mut projected = Vec::with_capacity(matched.len());
            for document in &matched {
                projected.push(project_document(document, projection, false)?);
            }
            matched = projected;
        }

        let limit = request.limit.min(1000) as usize;
        let has_more = matched.len() > limit;
        matched.truncate(limit);
        let documents = matched
            .into_iter()
            .map(ejson::document_row)
            .collect::<CoreResult<Vec<_>>>()?;
        Ok(DocumentPage {
            documents,
            has_more,
            total,
            total_is_estimate,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    async fn aggregate(&self, request: DocumentAggregateRequest) -> CoreResult<DocumentPage> {
        let is_write = pipeline_is_write(&request.pipeline)?;
        if is_write {
            ensure_writable(self.read_only || request.read_only)?;
            return Err(CoreError::Unsupported(
                "write aggregation stages are not supported by the demo provider",
            ));
        }
        if request
            .cancel
            .as_ref()
            .is_some_and(kestrel_core::CancellationToken::is_cancelled)
        {
            return Err(CoreError::Cancelled);
        }
        let started = Instant::now();
        let stages = ejson::parse_pipeline(&request.pipeline)?;

        let state = read_state(&self.state);
        let documents = state
            .get(&request.database)
            .and_then(|collections| collections.get(&request.collection))
            .map(|collection| collection.documents.clone())
            .unwrap_or_default();
        drop(state);

        let mut working = documents;
        for stage in &stages {
            if stage.len() != 1 {
                return Err(CoreError::Query(
                    "Aggregation pipeline stages must contain exactly one key".to_string(),
                ));
            }
            let Some((name, argument)) = stage.iter().next() else {
                continue;
            };
            match name.as_str() {
                "$match" => {
                    let Bson::Document(filter) = argument else {
                        return Err(CoreError::Query(
                            "$match stage requires a document".to_string(),
                        ));
                    };
                    let mut matched = Vec::with_capacity(working.len());
                    for document in &working {
                        if matches_filter(document, filter)? {
                            matched.push(document.clone());
                        }
                    }
                    working = matched;
                }
                "$sort" => {
                    let Bson::Document(sort) = argument else {
                        return Err(CoreError::Query(
                            "$sort stage requires a document".to_string(),
                        ));
                    };
                    sort_documents(&mut working, sort)?;
                }
                "$skip" => {
                    let skip = non_negative_integer(argument, "$skip")?;
                    let skip = usize::try_from(skip).unwrap_or(usize::MAX);
                    if skip >= working.len() {
                        working.clear();
                    } else {
                        working.drain(..skip);
                    }
                }
                "$limit" => {
                    let limit = non_negative_integer(argument, "$limit")?;
                    if limit == 0 {
                        return Err(CoreError::Query(
                            "$limit must be a positive integer".to_string(),
                        ));
                    }
                    working.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
                }
                "$project" => {
                    let Bson::Document(projection) = argument else {
                        return Err(CoreError::Query(
                            "$project stage requires a document".to_string(),
                        ));
                    };
                    let mut projected = Vec::with_capacity(working.len());
                    for document in &working {
                        projected.push(project_document(document, projection, true)?);
                    }
                    working = projected;
                }
                "$count" => {
                    let Bson::String(field) = argument else {
                        return Err(CoreError::Query(
                            "$count stage requires a field name".to_string(),
                        ));
                    };
                    if field.is_empty() || field.starts_with('$') || field.contains('.') {
                        return Err(CoreError::Query("$count field name is invalid".to_string()));
                    }
                    working = if working.is_empty() {
                        Vec::new()
                    } else {
                        let mut document = Document::new();
                        document.insert(field.clone(), integer_bson(working.len() as u64));
                        vec![document]
                    };
                }
                "$group" => {
                    let Bson::Document(group) = argument else {
                        return Err(CoreError::Query(
                            "$group stage requires a document".to_string(),
                        ));
                    };
                    working = group_stage(&working, group)?;
                }
                _ => {
                    return Err(CoreError::Unsupported(
                        "this aggregation stage is not supported by the demo provider",
                    ));
                }
            }
        }

        let skip = usize::try_from(request.skip).unwrap_or(usize::MAX);
        if skip >= working.len() {
            working.clear();
        } else {
            working.drain(..skip);
        }
        let limit = request.limit.min(1000) as usize;
        let has_more = working.len() > limit;
        working.truncate(limit);
        let documents = working
            .into_iter()
            .map(ejson::document_row)
            .collect::<CoreResult<Vec<_>>>()?;
        Ok(DocumentPage {
            documents,
            has_more,
            total: None,
            total_is_estimate: false,
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }

    async fn insert_document(
        &self,
        database: &str,
        collection: &str,
        doc_json: &str,
    ) -> CoreResult<String> {
        ensure_writable(self.read_only)?;
        let mut document = ejson::parse_document(doc_json)?;
        let id = match document.get("_id") {
            Some(id) => id.clone(),
            None => {
                let id = Bson::ObjectId(ObjectId::new());
                document = with_id_first(document, id.clone());
                id
            }
        };
        let canonical_id = ejson::canonical_extjson(id.clone())?;

        let mut state = write_state(&self.state);
        let collections = state.entry(database.to_string()).or_default();
        let collection = collections
            .entry(collection.to_string())
            .or_insert_with(DemoCollection::new_collection);
        if matches!(collection.collection_type, CollectionType::View) {
            return Err(CoreError::Query("cannot insert into a view".to_string()));
        }
        if collection
            .documents
            .iter()
            .any(|existing| existing.get("_id").is_some_and(|value| bson_eq(value, &id)))
        {
            return Err(CoreError::Query(
                "duplicate key error: a document with this _id already exists".to_string(),
            ));
        }
        collection.documents.push(document);
        Ok(canonical_id)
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
            Some(existing) if !bson_eq(existing, &id_bson) => {
                return Err(CoreError::Query(
                    "replacement document _id does not match the requested document _id"
                        .to_string(),
                ));
            }
            Some(_) => {}
            None => {
                document = with_id_first(document, id_bson.clone());
            }
        }

        let mut state = write_state(&self.state);
        let Some(collection) = state
            .get_mut(database)
            .and_then(|collections| collections.get_mut(collection))
        else {
            return Err(CoreError::Query(
                "no document matched the replacement filter".to_string(),
            ));
        };
        if matches!(collection.collection_type, CollectionType::View) {
            return Err(CoreError::Query(
                "cannot replace documents in a view".to_string(),
            ));
        }
        let Some(position) = collection.documents.iter().position(|existing| {
            existing
                .get("_id")
                .is_some_and(|value| bson_eq(value, &id_bson))
        }) else {
            return Err(CoreError::Query(
                "no document matched the replacement filter".to_string(),
            ));
        };
        collection.documents[position] = document;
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
        let mut state = write_state(&self.state);
        let Some(collection) = state
            .get_mut(database)
            .and_then(|collections| collections.get_mut(collection))
        else {
            return Ok(false);
        };
        if matches!(collection.collection_type, CollectionType::View) {
            return Err(CoreError::Query(
                "cannot delete documents from a view".to_string(),
            ));
        }
        let Some(position) = collection.documents.iter().position(|existing| {
            existing
                .get("_id")
                .is_some_and(|value| bson_eq(value, &id_bson))
        }) else {
            return Ok(false);
        };
        collection.documents.remove(position);
        Ok(true)
    }
}

/// Factory for the in-process demo MongoDB server.
pub struct DemoMongoDbFactory;

#[async_trait]
impl ProviderFactory for DemoMongoDbFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::MongoDb
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(DemoMongoDbConnection::new(
            profile.id,
            profile.read_only,
        )))
    }
}

/// The MongoDB profile seeded by the demo mode.
pub fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::new(
        "catalog-dev",
        ServiceKind::MongoDb,
        Environment::Dev,
        "mongo.catalog.internal",
        AuthMethod::Credentials {
            username: "kestrel".to_string(),
            secret_key: SecretKey::for_profile(Uuid::nil()),
        },
    );
    profile.auth = AuthMethod::Credentials {
        username: "kestrel".to_string(),
        secret_key: SecretKey::for_profile(profile.id),
    };
    profile.port = Some(27017);
    profile.database = Some("shop".to_string());
    profile.auth_source = Some("admin".to_string());
    profile.tls = TlsMode::Prefer;
    profile.read_only = false;
    profile
}

// ---------------------------------------------------------------------------
// Filter matching
// ---------------------------------------------------------------------------

fn matches_filter(document: &Document, filter: &Document) -> CoreResult<bool> {
    for (key, condition) in filter {
        match key.as_str() {
            "$and" => {
                let Bson::Array(filters) = condition else {
                    return Err(CoreError::Query(
                        "$and requires an array of filter documents".to_string(),
                    ));
                };
                for filter in filters {
                    let Bson::Document(filter) = filter else {
                        return Err(CoreError::Query(
                            "$and entries must be filter documents".to_string(),
                        ));
                    };
                    if !matches_filter(document, filter)? {
                        return Ok(false);
                    }
                }
            }
            "$or" => {
                let Bson::Array(filters) = condition else {
                    return Err(CoreError::Query(
                        "$or requires an array of filter documents".to_string(),
                    ));
                };
                let mut any = false;
                for filter in filters {
                    let Bson::Document(filter) = filter else {
                        return Err(CoreError::Query(
                            "$or entries must be filter documents".to_string(),
                        ));
                    };
                    if matches_filter(document, filter)? {
                        any = true;
                        break;
                    }
                }
                if !any {
                    return Ok(false);
                }
            }
            key if key.starts_with('$') => {
                return Err(CoreError::Unsupported(
                    "this filter operator is not supported by the demo provider",
                ));
            }
            field => {
                let values = resolve_path(document, field);
                if !condition_matches(&values, condition)? {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

fn condition_matches(values: &[&Bson], condition: &Bson) -> CoreResult<bool> {
    let operator_document = match condition {
        Bson::Document(document) if document.keys().any(|key| key.starts_with('$')) => {
            Some(document)
        }
        _ => None,
    };
    let Some(operators) = operator_document else {
        return Ok(values
            .iter()
            .any(|value| field_value_equals(value, condition)));
    };

    let options = match operators.get("$options") {
        Some(Bson::String(options)) => options.as_str(),
        Some(_) => {
            return Err(CoreError::Query("$options must be a string".to_string()));
        }
        None => "",
    };

    for (operator, operand) in operators {
        if operator == "$options" {
            continue;
        }
        let matched = match operator.as_str() {
            "$eq" => values
                .iter()
                .any(|value| field_value_equals(value, operand)),
            "$ne" => !values
                .iter()
                .any(|value| field_value_equals(value, operand)),
            "$gt" => values.iter().any(|value| {
                field_values(value)
                    .any(|candidate| compare_bson(candidate, operand) == Some(Ordering::Greater))
            }),
            "$gte" => values.iter().any(|value| {
                field_values(value).any(|candidate| {
                    matches!(
                        compare_bson(candidate, operand),
                        Some(Ordering::Greater | Ordering::Equal)
                    )
                })
            }),
            "$lt" => values.iter().any(|value| {
                field_values(value)
                    .any(|candidate| compare_bson(candidate, operand) == Some(Ordering::Less))
            }),
            "$lte" => values.iter().any(|value| {
                field_values(value).any(|candidate| {
                    matches!(
                        compare_bson(candidate, operand),
                        Some(Ordering::Less | Ordering::Equal)
                    )
                })
            }),
            "$in" => {
                let Bson::Array(candidates) = operand else {
                    return Err(CoreError::Query(
                        "$in requires an array operand".to_string(),
                    ));
                };
                values.iter().any(|value| {
                    candidates
                        .iter()
                        .any(|candidate| field_value_equals(value, candidate))
                })
            }
            "$nin" => {
                let Bson::Array(candidates) = operand else {
                    return Err(CoreError::Query(
                        "$nin requires an array operand".to_string(),
                    ));
                };
                !values.iter().any(|value| {
                    candidates
                        .iter()
                        .any(|candidate| field_value_equals(value, candidate))
                })
            }
            "$exists" => {
                let Bson::Boolean(expected) = operand else {
                    return Err(CoreError::Query(
                        "$exists requires a boolean operand".to_string(),
                    ));
                };
                (!values.is_empty()) == *expected
            }
            "$regex" => regex_operand_matches(values, operand, options)?,
            _ => {
                return Err(CoreError::Unsupported(
                    "this filter operator is not supported by the demo provider",
                ));
            }
        };
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

fn regex_operand_matches(values: &[&Bson], operand: &Bson, options: &str) -> CoreResult<bool> {
    let (pattern, option_text) = match operand {
        Bson::String(pattern) => (pattern.clone(), options.to_string()),
        Bson::RegularExpression(regex) => (
            regex.pattern.clone(),
            format!("{}{}", regex.options, options),
        ),
        _ => {
            return Err(CoreError::Query(
                "$regex requires a string or regular expression operand".to_string(),
            ));
        }
    };
    let case_insensitive = parse_regex_options(&option_text)?;
    for value in values {
        for candidate in field_values(value) {
            if let Bson::String(text) = candidate
                && simple_regex_match(&pattern, case_insensitive, text)?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn parse_regex_options(options: &str) -> CoreResult<bool> {
    let mut case_insensitive = false;
    for option in options.chars() {
        match option {
            'i' => case_insensitive = true,
            _ => {
                return Err(CoreError::Unsupported(
                    "this regular expression option is not supported by the demo provider",
                ));
            }
        }
    }
    Ok(case_insensitive)
}

fn field_value_equals(value: &Bson, operand: &Bson) -> bool {
    bson_eq(value, operand)
        || match value {
            Bson::Array(items) => items.iter().any(|item| bson_eq(item, operand)),
            _ => false,
        }
}

fn field_values(value: &Bson) -> Box<dyn Iterator<Item = &Bson> + '_> {
    match value {
        Bson::Array(items) => Box::new(items.iter()),
        other => Box::new(std::iter::once(other)),
    }
}

fn resolve_path<'a>(document: &'a Document, path: &str) -> Vec<&'a Bson> {
    if path.is_empty() {
        return Vec::new();
    }
    let segments: Vec<&str> = path.split('.').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Vec::new();
    }
    let mut values = Vec::new();
    if let Some(first) = document.get(segments[0]) {
        resolve_segments(first, &segments[1..], &mut values);
    }
    values
}

fn resolve_segments<'a>(value: &'a Bson, segments: &[&str], output: &mut Vec<&'a Bson>) {
    if segments.is_empty() {
        output.push(value);
        return;
    }
    let segment = segments[0];
    match value {
        Bson::Document(document) => {
            if let Some(next) = document.get(segment) {
                resolve_segments(next, &segments[1..], output);
            }
        }
        Bson::Array(items) => {
            if let Ok(index) = segment.parse::<usize>() {
                if let Some(next) = items.get(index) {
                    resolve_segments(next, &segments[1..], output);
                }
            } else {
                for item in items {
                    if let Bson::Document(document) = item
                        && let Some(next) = document.get(segment)
                    {
                        resolve_segments(next, &segments[1..], output);
                    }
                }
            }
        }
        _ => {}
    }
}

fn bson_eq(left: &Bson, right: &Bson) -> bool {
    match (left, right) {
        (Bson::DateTime(left), Bson::DateTime(right)) => {
            left.timestamp_millis() == right.timestamp_millis()
        }
        _ => {
            if let (Some(left), Some(right)) = (numeric_value(left), numeric_value(right)) {
                return numeric_equal(left, right);
            }
            left == right
        }
    }
}

fn compare_bson(left: &Bson, right: &Bson) -> Option<Ordering> {
    match (left, right) {
        (Bson::String(left), Bson::String(right)) => Some(left.cmp(right)),
        (Bson::Boolean(left), Bson::Boolean(right)) => Some(left.cmp(right)),
        (Bson::DateTime(left), Bson::DateTime(right)) => {
            Some(left.timestamp_millis().cmp(&right.timestamp_millis()))
        }
        (Bson::ObjectId(left), Bson::ObjectId(right)) => Some(left.to_hex().cmp(&right.to_hex())),
        (Bson::Null, Bson::Null) => Some(Ordering::Equal),
        _ => {
            let left = numeric_value(left)?;
            let right = numeric_value(right)?;
            numeric_compare(left, right)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Numeric {
    Int(i64),
    Float(f64),
}

fn numeric_value(value: &Bson) -> Option<Numeric> {
    match value {
        Bson::Int32(value) => Some(Numeric::Int(i64::from(*value))),
        Bson::Int64(value) => Some(Numeric::Int(*value)),
        Bson::Double(value) => Some(Numeric::Float(*value)),
        Bson::Decimal128(value) => value.to_string().parse::<f64>().ok().map(Numeric::Float),
        _ => None,
    }
}

fn numeric_as_f64(value: Numeric) -> f64 {
    match value {
        Numeric::Int(value) => value as f64,
        Numeric::Float(value) => value,
    }
}

fn numeric_equal(left: Numeric, right: Numeric) -> bool {
    match (left, right) {
        (Numeric::Int(left), Numeric::Int(right)) => left == right,
        _ => numeric_as_f64(left) == numeric_as_f64(right),
    }
}

fn numeric_compare(left: Numeric, right: Numeric) -> Option<Ordering> {
    match (left, right) {
        (Numeric::Int(left), Numeric::Int(right)) => Some(left.cmp(&right)),
        _ => numeric_as_f64(left).partial_cmp(&numeric_as_f64(right)),
    }
}

// ---------------------------------------------------------------------------
// Sorting
// ---------------------------------------------------------------------------

fn sort_documents(documents: &mut [Document], sort: &Document) -> CoreResult<()> {
    if sort.is_empty() {
        return Ok(());
    }
    let mut keys = Vec::with_capacity(sort.len());
    for (field, direction) in sort {
        if field.is_empty() || field.starts_with('$') {
            return Err(CoreError::Unsupported(
                "this sort specification is not supported by the demo provider",
            ));
        }
        let descending = match direction {
            Bson::Int32(1) | Bson::Int64(1) => false,
            Bson::Int32(-1) | Bson::Int64(-1) => true,
            Bson::Double(value) if *value == 1.0 => false,
            Bson::Double(value) if *value == -1.0 => true,
            _ => {
                return Err(CoreError::Query(format!(
                    "invalid sort direction for field `{field}`"
                )));
            }
        };
        keys.push((field.clone(), descending));
    }
    documents.sort_by(|left, right| {
        for (field, descending) in &keys {
            let left_value = resolve_path(left, field).first().copied();
            let right_value = resolve_path(right, field).first().copied();
            let mut ordering = compare_sort_values(left_value, right_value);
            if *descending {
                ordering = ordering.reverse();
            }
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        Ordering::Equal
    });
    Ok(())
}

fn compare_sort_values(left: Option<&Bson>, right: Option<&Bson>) -> Ordering {
    match (left, right) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(left), Some(right)) => compare_bson(left, right)
            .unwrap_or_else(|| bson_type_rank(left).cmp(&bson_type_rank(right))),
    }
}

fn bson_type_rank(value: &Bson) -> u8 {
    match value {
        Bson::Null => 1,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => 2,
        Bson::String(_) => 3,
        Bson::Document(_) => 4,
        Bson::Array(_) => 5,
        Bson::Binary(_) => 6,
        Bson::ObjectId(_) => 7,
        Bson::Boolean(_) => 8,
        Bson::DateTime(_) => 9,
        _ => 10,
    }
}

// ---------------------------------------------------------------------------
// Projection
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct ProjectionNode {
    all: bool,
    children: BTreeMap<String, ProjectionNode>,
}

impl ProjectionNode {
    fn insert_path(&mut self, path: &str) {
        let mut node = self;
        for segment in path.split('.') {
            node = node.children.entry(segment.to_string()).or_default();
        }
        node.all = true;
    }
}

fn projection_switch(value: &Bson) -> Option<bool> {
    match value {
        Bson::Int32(1) | Bson::Int64(1) => Some(true),
        Bson::Int32(0) | Bson::Int64(0) => Some(false),
        Bson::Double(value) if *value == 1.0 => Some(true),
        Bson::Double(value) if *value == 0.0 => Some(false),
        Bson::Boolean(value) => Some(*value),
        _ => None,
    }
}

fn project_document(
    document: &Document,
    projection: &Document,
    allow_expressions: bool,
) -> CoreResult<Document> {
    if projection.is_empty() {
        return Ok(document.clone());
    }
    let mut entries = Vec::new();
    let mut computed = Vec::new();
    for (field, value) in projection {
        if field.is_empty() {
            return Err(CoreError::Query(
                "projection field name must not be empty".to_string(),
            ));
        }
        if let Some(include) = projection_switch(value) {
            entries.push((field.clone(), include));
        } else if allow_expressions {
            validate_projection_expression(value)?;
            computed.push((field.clone(), value.clone()));
        } else {
            return Err(CoreError::Unsupported(
                "this projection is not supported by the demo provider",
            ));
        }
    }

    let has_inclusion = !computed.is_empty() || entries.iter().any(|(_, include)| *include);
    if has_inclusion {
        for (field, include) in &entries {
            if !*include && field != "_id" {
                return Err(CoreError::Unsupported(
                    "mixing inclusion and exclusion in a projection is not supported by the demo \
                     provider",
                ));
            }
        }
        let mut include_node = ProjectionNode::default();
        let mut id_specified = false;
        for (field, include) in &entries {
            if field == "_id" {
                id_specified = true;
            }
            if *include {
                include_node.insert_path(field);
            }
        }
        if !id_specified {
            include_node.children.insert(
                "_id".to_string(),
                ProjectionNode {
                    all: true,
                    children: BTreeMap::new(),
                },
            );
        }
        let mut projected = apply_include(document, &include_node)?;
        for (field, expression) in &computed {
            if field.contains('.') || field.starts_with('$') {
                return Err(CoreError::Unsupported(
                    "computed projection field paths are not supported by the demo provider",
                ));
            }
            if field == "_id" {
                projected.remove("_id");
            }
            if let Some(value) = evaluate_projection_expression(document, expression)? {
                projected.insert(field.clone(), value);
            }
        }
        Ok(projected)
    } else if entries.iter().any(|(_, include)| !*include) {
        let mut exclude_node = ProjectionNode::default();
        for (field, include) in &entries {
            if !*include {
                exclude_node.insert_path(field);
            }
        }
        apply_exclude(document, &exclude_node)
    } else {
        Ok(document.clone())
    }
}

fn validate_projection_expression(value: &Bson) -> CoreResult<()> {
    if let Bson::String(path) = value
        && path.starts_with("$$")
    {
        return Err(CoreError::Unsupported(
            "projection variables are not supported by the demo provider",
        ));
    }
    match value {
        Bson::Document(document) => {
            if document.len() == 1 && document.contains_key("$literal") {
                return Ok(());
            }
            if document.keys().any(|key| key.starts_with('$'))
                || document.values().any(expression_like)
            {
                return Err(CoreError::Unsupported(
                    "projection operators are not supported by the demo provider",
                ));
            }
            Ok(())
        }
        Bson::Array(items) => {
            if items.iter().any(expression_like) {
                return Err(CoreError::Unsupported(
                    "projection array expressions are not supported by the demo provider",
                ));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn expression_like(value: &Bson) -> bool {
    match value {
        Bson::String(text) => text.starts_with('$'),
        Bson::Document(document) => {
            document.keys().any(|key| key.starts_with('$'))
                || document.values().any(expression_like)
        }
        Bson::Array(items) => items.iter().any(expression_like),
        _ => false,
    }
}

fn evaluate_projection_expression(
    document: &Document,
    expression: &Bson,
) -> CoreResult<Option<Bson>> {
    match expression {
        Bson::String(path) if path.starts_with('$') => {
            let path = &path[1..];
            if path.is_empty() || path.starts_with('$') {
                return Err(CoreError::Unsupported(
                    "projection variables are not supported by the demo provider",
                ));
            }
            Ok(resolve_path(document, path)
                .first()
                .map(|value| (*value).clone()))
        }
        Bson::Document(doc) if doc.len() == 1 && doc.contains_key("$literal") => {
            Ok(doc.get("$literal").cloned())
        }
        other => Ok(Some(other.clone())),
    }
}

fn apply_include(document: &Document, node: &ProjectionNode) -> CoreResult<Document> {
    if node.all {
        return Ok(document.clone());
    }
    let mut output = Document::new();
    for (key, value) in document {
        let Some(child) = node.children.get(key) else {
            continue;
        };
        if child.all {
            output.insert(key.clone(), value.clone());
            continue;
        }
        match value {
            Bson::Document(subdocument) => {
                output.insert(
                    key.clone(),
                    Bson::Document(apply_include(subdocument, child)?),
                );
            }
            _ => {
                return Err(CoreError::Unsupported(
                    "projection through a non-document field is not supported by the demo provider",
                ));
            }
        }
    }
    Ok(output)
}

fn apply_exclude(document: &Document, node: &ProjectionNode) -> CoreResult<Document> {
    if node.all {
        return Ok(Document::new());
    }
    let mut output = Document::new();
    for (key, value) in document {
        match node.children.get(key) {
            None => {
                output.insert(key.clone(), value.clone());
            }
            Some(child) if child.all => {}
            Some(child) => match value {
                Bson::Document(subdocument) => {
                    output.insert(
                        key.clone(),
                        Bson::Document(apply_exclude(subdocument, child)?),
                    );
                }
                _ => {
                    return Err(CoreError::Unsupported(
                        "projection through a non-document field is not supported by the demo \
                         provider",
                    ));
                }
            },
        }
    }
    Ok(output)
}

// ---------------------------------------------------------------------------
// Aggregation helpers
// ---------------------------------------------------------------------------

fn non_negative_integer(value: &Bson, stage: &str) -> CoreResult<u64> {
    match value {
        Bson::Int32(value) if *value >= 0 => Ok(*value as u64),
        Bson::Int64(value) if *value >= 0 => Ok(*value as u64),
        _ => Err(CoreError::Query(format!(
            "{stage} requires a non-negative integer"
        ))),
    }
}

fn integer_bson(value: u64) -> Bson {
    match i32::try_from(value) {
        Ok(value) => Bson::Int32(value),
        Err(_) => Bson::Int64(i64::try_from(value).unwrap_or(i64::MAX)),
    }
}

#[derive(Debug, Clone, Copy)]
enum AccumulatorKind {
    Sum,
    Avg,
}

#[derive(Debug, Clone)]
enum AccumulatorState {
    Sum(Numeric),
    Avg { sum: f64, count: u64 },
}

impl AccumulatorState {
    fn new(kind: AccumulatorKind) -> Self {
        match kind {
            AccumulatorKind::Sum => Self::Sum(Numeric::Int(0)),
            AccumulatorKind::Avg => Self::Avg { sum: 0.0, count: 0 },
        }
    }

    fn accumulate(&mut self, value: Numeric) {
        match self {
            Self::Sum(current) => {
                *current = match (*current, value) {
                    (Numeric::Int(left), Numeric::Int(right)) => match left.checked_add(right) {
                        Some(sum) => Numeric::Int(sum),
                        None => Numeric::Float(left as f64 + right as f64),
                    },
                    (Numeric::Int(left), Numeric::Float(right)) => {
                        Numeric::Float(left as f64 + right)
                    }
                    (Numeric::Float(left), Numeric::Int(right)) => {
                        Numeric::Float(left + right as f64)
                    }
                    (Numeric::Float(left), Numeric::Float(right)) => Numeric::Float(left + right),
                };
            }
            Self::Avg { sum, count } => {
                *sum += numeric_as_f64(value);
                *count += 1;
            }
        }
    }

    fn finish(&self) -> Bson {
        match self {
            Self::Sum(Numeric::Int(value)) => match i32::try_from(*value) {
                Ok(value) => Bson::Int32(value),
                Err(_) => Bson::Int64(*value),
            },
            Self::Sum(Numeric::Float(value)) => Bson::Double(*value),
            Self::Avg { sum, count } => {
                if *count == 0 {
                    Bson::Null
                } else {
                    Bson::Double(*sum / *count as f64)
                }
            }
        }
    }
}

struct GroupState {
    key: Bson,
    accumulators: Vec<AccumulatorState>,
}

fn group_stage(documents: &[Document], group: &Document) -> CoreResult<Vec<Document>> {
    let Some(id_expression) = group.get("_id") else {
        return Err(CoreError::Query(
            "$group stage requires an _id expression".to_string(),
        ));
    };
    let mut accumulator_specs: Vec<(String, AccumulatorKind, Bson)> = Vec::new();
    for (field, value) in group {
        if field == "_id" {
            continue;
        }
        if field.is_empty() || field.starts_with('$') || field.contains('.') {
            return Err(CoreError::Query(
                "$group output field name is invalid".to_string(),
            ));
        }
        let Bson::Document(accumulator) = value else {
            return Err(CoreError::Query(
                "$group accumulator must be a document".to_string(),
            ));
        };
        if accumulator.len() != 1 {
            return Err(CoreError::Unsupported(
                "multi-key $group accumulators are not supported by the demo provider",
            ));
        }
        let Some((operator, operand)) = accumulator.iter().next() else {
            continue;
        };
        let kind = match operator.as_str() {
            "$sum" => AccumulatorKind::Sum,
            "$avg" => AccumulatorKind::Avg,
            _ => {
                return Err(CoreError::Unsupported(
                    "this $group accumulator is not supported by the demo provider",
                ));
            }
        };
        validate_group_operand(operand)?;
        accumulator_specs.push((field.clone(), kind, operand.clone()));
    }

    let mut groups: Vec<GroupState> = Vec::new();
    for document in documents {
        let key = evaluate_group_key(document, id_expression)?;
        let index = match groups.iter().position(|group| bson_eq(&group.key, &key)) {
            Some(index) => index,
            None => {
                groups.push(GroupState {
                    key: key.clone(),
                    accumulators: accumulator_specs
                        .iter()
                        .map(|(_, kind, _)| AccumulatorState::new(*kind))
                        .collect(),
                });
                groups.len() - 1
            }
        };
        for (slot, (_, _, operand)) in accumulator_specs.iter().enumerate() {
            if let Some(value) = evaluate_numeric_operand(document, operand)? {
                groups[index].accumulators[slot].accumulate(value);
            }
        }
    }

    let mut output = Vec::with_capacity(groups.len());
    for group in groups {
        let mut document = Document::new();
        document.insert("_id", group.key);
        for ((field, _, _), state) in accumulator_specs.iter().zip(group.accumulators.iter()) {
            document.insert(field.clone(), state.finish());
        }
        output.push(document);
    }
    Ok(output)
}

fn validate_group_operand(operand: &Bson) -> CoreResult<()> {
    match operand {
        Bson::String(path) if path.starts_with("$$") => Err(CoreError::Unsupported(
            "$group variables are not supported by the demo provider",
        )),
        Bson::Document(document) if document.keys().any(|key| key.starts_with('$')) => {
            Err(CoreError::Unsupported(
                "$group expression operators are not supported by the demo provider",
            ))
        }
        Bson::Array(_) => Err(CoreError::Unsupported(
            "$group array operands are not supported by the demo provider",
        )),
        _ => Ok(()),
    }
}

fn evaluate_group_key(document: &Document, expression: &Bson) -> CoreResult<Bson> {
    match expression {
        Bson::String(path) if path.starts_with('$') => {
            let path = &path[1..];
            if path.is_empty() || path.starts_with('$') {
                return Err(CoreError::Unsupported(
                    "$group variables are not supported by the demo provider",
                ));
            }
            Ok(resolve_path(document, path)
                .first()
                .map(|value| (*value).clone())
                .unwrap_or(Bson::Null))
        }
        Bson::Document(_) | Bson::Array(_) => Err(CoreError::Unsupported(
            "composite $group keys are not supported by the demo provider",
        )),
        other => Ok(other.clone()),
    }
}

fn evaluate_numeric_operand(document: &Document, operand: &Bson) -> CoreResult<Option<Numeric>> {
    match operand {
        Bson::String(path) if path.starts_with('$') => {
            let path = &path[1..];
            if path.is_empty() || path.starts_with('$') {
                return Err(CoreError::Unsupported(
                    "$group variables are not supported by the demo provider",
                ));
            }
            Ok(resolve_path(document, path)
                .first()
                .and_then(|value| numeric_value(value)))
        }
        Bson::Document(_) | Bson::Array(_) => Ok(None),
        other => Ok(numeric_value(other)),
    }
}

// ---------------------------------------------------------------------------
// Minimal regular expression engine for demo filters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum RegexAtom {
    Literal(char),
    Any,
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl RegexAtom {
    fn matches(&self, candidate: char) -> bool {
        match self {
            Self::Literal(expected) => candidate == *expected,
            Self::Any => true,
            Self::Digit => candidate.is_ascii_digit(),
            Self::NotDigit => !candidate.is_ascii_digit(),
            Self::Word => candidate.is_ascii_alphanumeric() || candidate == '_',
            Self::NotWord => !(candidate.is_ascii_alphanumeric() || candidate == '_'),
            Self::Space => candidate.is_whitespace(),
            Self::NotSpace => !candidate.is_whitespace(),
            Self::Class { negated, ranges } => {
                let contained = ranges
                    .iter()
                    .any(|(start, end)| candidate >= *start && candidate <= *end);
                contained != *negated
            }
        }
    }
}

#[derive(Debug, Clone)]
struct RegexToken {
    atom: RegexAtom,
    min: usize,
    max: Option<usize>,
}

fn simple_regex_match(pattern: &str, case_insensitive: bool, text: &str) -> CoreResult<bool> {
    let pattern = if case_insensitive {
        pattern.to_ascii_lowercase()
    } else {
        pattern.to_string()
    };
    let text = if case_insensitive {
        text.to_ascii_lowercase()
    } else {
        text.to_string()
    };
    let (anchor_start, anchor_end, tokens) = parse_regex(&pattern)?;
    let characters: Vec<char> = text.chars().collect();
    if anchor_start {
        return Ok(match_tokens(&tokens, 0, &characters, 0, anchor_end));
    }
    for start in 0..=characters.len() {
        if match_tokens(&tokens, 0, &characters, start, anchor_end) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn parse_regex(pattern: &str) -> CoreResult<(bool, bool, Vec<RegexToken>)> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut index = 0;
    let anchor_start = chars.first() == Some(&'^');
    if anchor_start {
        index += 1;
    }
    let anchor_end = chars
        .get(index..)
        .is_some_and(|rest| rest.last() == Some(&'$'));
    let end_index = if anchor_end {
        chars.len() - 1
    } else {
        chars.len()
    };
    let mut tokens = Vec::new();
    while index < end_index {
        let ch = chars[index];
        if matches!(ch, '(' | ')' | '|' | '{' | '}' | '^' | '$') {
            return Err(CoreError::Unsupported(
                "this regular expression feature is not supported by the demo provider",
            ));
        }
        let atom = parse_regex_atom(&chars, &mut index, end_index)?;
        let mut min = 1;
        let mut max = Some(1);
        if index < end_index {
            match chars[index] {
                '*' => {
                    min = 0;
                    max = None;
                    index += 1;
                }
                '+' => {
                    min = 1;
                    max = None;
                    index += 1;
                }
                '?' => {
                    min = 0;
                    max = Some(1);
                    index += 1;
                }
                _ => {}
            }
        }
        if index < end_index && matches!(chars[index], '*' | '+' | '?') {
            return Err(CoreError::Unsupported(
                "this regular expression quantifier is not supported by the demo provider",
            ));
        }
        tokens.push(RegexToken { atom, min, max });
    }
    Ok((anchor_start, anchor_end, tokens))
}

fn parse_regex_atom(chars: &[char], index: &mut usize, end: usize) -> CoreResult<RegexAtom> {
    let ch = chars[*index];
    *index += 1;
    let atom = match ch {
        '.' => RegexAtom::Any,
        '[' => parse_regex_class(chars, index, end)?,
        '\\' => {
            if *index >= end {
                return Err(CoreError::Query(
                    "regular expression ends with an escape".to_string(),
                ));
            }
            let escaped = chars[*index];
            *index += 1;
            match escaped {
                'd' => RegexAtom::Digit,
                'D' => RegexAtom::NotDigit,
                'w' => RegexAtom::Word,
                'W' => RegexAtom::NotWord,
                's' => RegexAtom::Space,
                'S' => RegexAtom::NotSpace,
                other => RegexAtom::Literal(other),
            }
        }
        other => RegexAtom::Literal(other),
    };
    Ok(atom)
}

fn parse_regex_class(chars: &[char], index: &mut usize, end: usize) -> CoreResult<RegexAtom> {
    let mut negated = false;
    if *index < end && chars[*index] == '^' {
        negated = true;
        *index += 1;
    }
    let mut ranges = Vec::new();
    let mut first = true;
    while *index < end {
        let ch = chars[*index];
        if ch == ']' && !first {
            *index += 1;
            return Ok(RegexAtom::Class { negated, ranges });
        }
        first = false;
        let start = if ch == '\\' {
            *index += 1;
            if *index >= end {
                return Err(CoreError::Query(
                    "regular expression character class is incomplete".to_string(),
                ));
            }
            let escaped = chars[*index];
            *index += 1;
            match escaped {
                'd' => {
                    ranges.push(('0', '9'));
                    continue;
                }
                'w' => {
                    ranges.push(('a', 'z'));
                    ranges.push(('A', 'Z'));
                    ranges.push(('0', '9'));
                    ranges.push(('_', '_'));
                    continue;
                }
                's' => {
                    ranges.push((' ', ' '));
                    ranges.push(('\t', '\t'));
                    ranges.push(('\n', '\n'));
                    continue;
                }
                other => other,
            }
        } else {
            *index += 1;
            ch
        };
        if *index + 1 < end && chars[*index] == '-' && chars[*index + 1] != ']' {
            *index += 1;
            let range_end = if chars[*index] == '\\' {
                *index += 1;
                if *index >= end {
                    return Err(CoreError::Query(
                        "regular expression range is incomplete".to_string(),
                    ));
                }
                let escaped = chars[*index];
                *index += 1;
                escaped
            } else {
                let value = chars[*index];
                *index += 1;
                value
            };
            ranges.push((start, range_end));
        } else {
            ranges.push((start, start));
        }
    }
    Err(CoreError::Query(
        "regular expression character class is not closed".to_string(),
    ))
}

fn match_tokens(
    tokens: &[RegexToken],
    token_index: usize,
    text: &[char],
    position: usize,
    anchor_end: bool,
) -> bool {
    if token_index == tokens.len() {
        return !anchor_end || position == text.len();
    }
    let token = &tokens[token_index];
    let max_count = token.max.unwrap_or(text.len() - position);
    let mut positions = vec![position];
    while positions.len() - 1 < max_count
        && positions
            .last()
            .and_then(|&current| text.get(current))
            .is_some_and(|candidate| token.atom.matches(*candidate))
    {
        let next = positions.last().copied().unwrap_or(position) + 1;
        positions.push(next);
    }
    let maximum = positions.len() - 1;
    for used in (token.min..=maximum).rev() {
        if match_tokens(tokens, token_index + 1, text, positions[used], anchor_end) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{DocumentProvider, InMemorySecretStore, ProviderFactory};

    async fn connect(read_only: bool) -> Arc<DemoMongoDbConnection> {
        let profile = profile();
        Arc::new(DemoMongoDbConnection::new(profile.id, read_only))
    }

    #[tokio::test]
    async fn factory_connects_and_exposes_document_capability() {
        let profile = profile();
        let provider = DemoMongoDbFactory
            .connect(&profile, Arc::new(InMemorySecretStore::new()))
            .await
            .expect("demo connect");
        assert_eq!(provider.id(), profile.id);
        assert_eq!(provider.kind(), ServiceKind::MongoDb);
        assert_eq!(provider.read_only(), profile.read_only);
        assert!(provider.clone().as_document().is_some());
    }

    fn find_request(filter: Option<&str>) -> DocumentFindRequest {
        DocumentFindRequest {
            database: "shop".to_string(),
            collection: "customers".to_string(),
            filter: filter.map(str::to_string),
            sort: None,
            projection: None,
            limit: 100,
            skip: 0,
            timeout: std::time::Duration::from_secs(1),
            cancel: None,
            read_only: false,
        }
    }

    #[test]
    fn seeded_data_covers_ejson_types_and_catalog_metadata() {
        let state = seed_state();
        let shop = state.get("shop").expect("shop database");
        for name in ["customers", "orders", "products"] {
            let collection = shop.get(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(collection.collection_type, CollectionType::Collection);
            assert!(!collection.documents.is_empty());
        }
        let customer = &shop["customers"].documents[0];
        let keys: Vec<&str> = customer.keys().map(String::as_str).collect();
        assert!(keys.contains(&"_id"));
        assert!(keys.contains(&"created_at"));
        assert!(keys.contains(&"lifetime_value"));
        assert!(keys.contains(&"external_id"));
        assert!(keys.contains(&"loyalty_points"));
        assert!(keys.contains(&"address"));
        assert!(keys.contains(&"tags"));
        assert!(matches!(customer.get("_id"), Some(Bson::ObjectId(_))));
        assert!(matches!(
            customer.get("created_at"),
            Some(Bson::DateTime(_))
        ));
        assert!(matches!(
            customer.get("lifetime_value"),
            Some(Bson::Decimal128(_))
        ));
        assert!(matches!(customer.get("external_id"), Some(Bson::Binary(_))));
        assert!(matches!(
            customer.get("loyalty_points"),
            Some(Bson::Int64(_))
        ));
        assert!(matches!(customer.get("address"), Some(Bson::Document(_))));
        assert!(matches!(customer.get("tags"), Some(Bson::Array(_))));

        let analytics = state.get("analytics").expect("analytics database");
        let events = &analytics["events"];
        assert_eq!(events.collection_type, CollectionType::Collection);
        let indexes = &events.indexes;
        let ttl = indexes
            .iter()
            .find(|index| index.name == "expire_at_1")
            .expect("ttl index");
        assert_eq!(ttl.ttl_seconds, Some(86_400));
        assert!(ttl.sparse);

        let view = &analytics["daily_totals"];
        assert_eq!(view.collection_type, CollectionType::View);
        assert!(!view.documents.is_empty());
    }

    #[test]
    fn profile_is_valid_and_points_at_demo_database() {
        let profile = profile();
        assert_eq!(profile.name, "catalog-dev");
        assert_eq!(profile.kind, ServiceKind::MongoDb);
        assert_eq!(profile.environment, Environment::Dev);
        assert_eq!(profile.port, Some(27017));
        assert_eq!(profile.database.as_deref(), Some("shop"));
        assert_eq!(profile.auth_source.as_deref(), Some("admin"));
        assert!(!profile.read_only);
        assert!(profile.validate().is_ok());
    }

    #[tokio::test]
    async fn catalog_listing_reports_databases_collections_views_and_indexes() {
        let provider = connect(false).await;
        assert_eq!(
            provider.list_databases().await.unwrap(),
            vec!["analytics".to_string(), "shop".to_string()]
        );
        let collections = provider.list_collections("shop").await.unwrap();
        let names: Vec<&str> = collections.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["customers", "orders", "products"]);
        assert!(collections.iter().all(|collection| {
            collection.collection_type == CollectionType::Collection
                && collection.doc_count_estimate.is_some()
        }));

        let analytics = provider.list_collections("analytics").await.unwrap();
        let view = analytics
            .iter()
            .find(|collection| collection.name == "daily_totals")
            .expect("view");
        assert_eq!(view.collection_type, CollectionType::View);
        assert_eq!(view.doc_count_estimate, None);

        let indexes = provider.list_indexes("shop", "customers").await.unwrap();
        let email = indexes
            .iter()
            .find(|index| index.name == "email_1")
            .expect("email index");
        assert_eq!(email.keys, vec![("email".to_string(), "1".to_string())]);
        assert!(email.unique);
        let partial = indexes
            .iter()
            .find(|index| index.name == "gold_customers_1")
            .expect("partial index");
        assert!(partial.sparse);
        assert_eq!(
            partial.partial_filter_ejson.as_deref(),
            Some(r#"{"tier":"gold"}"#)
        );

        let product_indexes = provider.list_indexes("shop", "products").await.unwrap();
        let text = product_indexes
            .iter()
            .find(|index| index.name == "name_text")
            .expect("text index");
        assert_eq!(
            text.keys,
            vec![
                ("name".to_string(), "text".to_string()),
                ("category".to_string(), "text".to_string())
            ]
        );
    }

    #[tokio::test]
    async fn find_filters_sort_skip_limit_totals_and_projection() {
        let provider = connect(false).await;

        let page = provider
            .find_documents(find_request(Some(r#"{"tier":"gold"}"#)))
            .await
            .unwrap();
        assert_eq!(page.documents.len(), 3);
        assert_eq!(page.total, Some(3));
        assert!(!page.total_is_estimate);

        let page = provider
            .find_documents(find_request(Some(
                r#"{"loyalty_points":{"$gt":{"$numberLong":"50000"}}}"#,
            )))
            .await
            .unwrap();
        assert_eq!(page.total, Some(2));
        assert_eq!(page.documents.len(), 2);

        let page = provider
            .find_documents(find_request(Some(
                r#"{"address.city":"Istanbul","tier":{"$in":["gold","silver"]}}"#,
            )))
            .await
            .unwrap();
        assert_eq!(page.total, Some(2));

        let page = provider
            .find_documents(find_request(Some(
                r#"{"$or":[{"tags":"vip"},{"tier":"bronze"}]}"#,
            )))
            .await
            .unwrap();
        assert!(page.documents.len() >= 5);

        let mut discount_request = find_request(Some(r#"{"discount_code":{"$exists":true}}"#));
        discount_request.collection = "orders".to_string();
        let page = provider.find_documents(discount_request).await.unwrap();
        assert_eq!(page.total, Some(6));
        assert_eq!(page.documents.len(), 6);

        let mut request = find_request(Some(r#"{"email":{"$regex":"^ayla@"}}"#));
        request.projection = Some(r#"{"name":1,"_id":0}"#.to_string());
        let page = provider.find_documents(request).await.unwrap();
        assert_eq!(page.documents.len(), 1);
        assert_eq!(page.documents[0].relaxed, r#"{"name":"Ayla Demir"}"#);
        assert_eq!(page.documents[0].id, None);

        let mut request = find_request(None);
        request.sort = Some(r#"{"loyalty_points":-1}"#.to_string());
        request.limit = 2;
        request.skip = 1;
        let page = provider.find_documents(request).await.unwrap();
        assert_eq!(page.documents.len(), 2);
        assert!(page.has_more);
        assert_eq!(page.total, Some(8));
        assert!(page.total_is_estimate);
        let first: serde_json::Value = serde_json::from_str(&page.documents[0].relaxed).unwrap();
        assert_eq!(first["email"], "funda@shop.test");

        let mut request = find_request(None);
        request.collection = "orders".to_string();
        request.filter = Some(r#"{"status":{"$ne":"cancelled"}}"#.to_string());
        let page = provider.find_documents(request).await.unwrap();
        assert_eq!(page.total, Some(9));

        let mut request = find_request(None);
        request.collection = "orders".to_string();
        request.filter = Some(r#"{"status":{"$nin":["cancelled","pending"]}}"#.to_string());
        let page = provider.find_documents(request).await.unwrap();
        assert_eq!(page.total, Some(6));
    }

    #[tokio::test]
    async fn aggregate_supports_match_sort_project_count_and_group() {
        let provider = connect(false).await;
        let request = |pipeline: &str| DocumentAggregateRequest {
            database: "shop".to_string(),
            collection: "orders".to_string(),
            pipeline: pipeline.to_string(),
            limit: 100,
            skip: 0,
            timeout: std::time::Duration::from_secs(1),
            cancel: None,
            read_only: false,
        };

        let page = provider
            .aggregate(request(
                r#"[{"$match":{"status":"paid"}},{"$sort":{"total":-1}},{"$project":{"status":1,"total":1,"_id":0}},{"$limit":2}]"#,
            ))
            .await
            .unwrap();
        assert_eq!(page.documents.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&page.documents[0].relaxed).unwrap();
        assert_eq!(first["status"], "paid");
        assert!(first.get("_id").is_none());

        let page = provider
            .aggregate(request(
                r#"[{"$match":{"status":{"$ne":"cancelled"}}},{"$count":"n"}]"#,
            ))
            .await
            .unwrap();
        assert_eq!(page.documents.len(), 1);
        let row: serde_json::Value = serde_json::from_str(&page.documents[0].relaxed).unwrap();
        assert_eq!(row["n"], 9);

        let page = provider
            .aggregate(request(
                r#"[{"$group":{"_id":"$status","count":{"$sum":1},"avg_total":{"$avg":"$total"}}},{"$sort":{"_id":1}}]"#,
            ))
            .await
            .unwrap();
        assert_eq!(page.documents.len(), 4);
        let rows: Vec<serde_json::Value> = page
            .documents
            .iter()
            .map(|row| serde_json::from_str(&row.relaxed).unwrap())
            .collect();
        assert_eq!(rows[0]["_id"], "cancelled");
        assert_eq!(rows[0]["count"], 3);
        assert!(rows[0]["avg_total"].as_f64().is_some());

        let page = provider
            .aggregate(request(r#"[{"$group":{"_id":null,"sum":{"$sum":1}}}]"#))
            .await
            .unwrap();
        let row: serde_json::Value = serde_json::from_str(&page.documents[0].relaxed).unwrap();
        assert_eq!(row["_id"], serde_json::Value::Null);
        assert_eq!(row["sum"], 12);

        let page = provider
            .aggregate(request(
                r#"[{"$group":{"_id":"$status","count":{"$sum":1}}}]"#,
            ))
            .await
            .unwrap();
        assert_eq!(page.documents.len(), 4);

        let page = provider
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$match":{"status":"missing"}}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: std::time::Duration::from_secs(1),
                cancel: None,
                read_only: false,
            })
            .await
            .unwrap();
        assert!(page.documents.is_empty());

        let error = provider
            .aggregate(request(r#"[{"$lookup":{"from":"customers"}}]"#))
            .await
            .expect_err("unsupported stage");
        assert!(matches!(error, CoreError::Unsupported(_)), "{error:?}");

        let error = provider
            .aggregate(request(
                r#"[{"$group":{"_id":"$status","max":{"$max":"$total"}}}]"#,
            ))
            .await
            .expect_err("unsupported accumulator");
        assert!(matches!(error, CoreError::Unsupported(_)), "{error:?}");
    }

    #[tokio::test]
    async fn aggregate_checks_write_pipeline_guard_before_unsupported() {
        let read_only = connect(true).await;
        let error = read_only
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$out":"archive"}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: std::time::Duration::from_secs(1),
                cancel: None,
                read_only: false,
            })
            .await
            .expect_err("read-only write pipeline");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );

        let writable = connect(false).await;
        let error = writable
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$merge":{"into":"archive"}}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: std::time::Duration::from_secs(1),
                cancel: None,
                read_only: false,
            })
            .await
            .expect_err("writable write pipeline unsupported");
        assert!(matches!(error, CoreError::Unsupported(_)), "{error:?}");

        let error = writable
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$out":"archive"}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: std::time::Duration::from_secs(1),
                cancel: None,
                read_only: true,
            })
            .await
            .expect_err("request read-only write pipeline");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );

        let page = writable
            .aggregate(DocumentAggregateRequest {
                database: "shop".to_string(),
                collection: "orders".to_string(),
                pipeline: r#"[{"$match":{}}]"#.to_string(),
                limit: 10,
                skip: 0,
                timeout: std::time::Duration::from_secs(1),
                cancel: None,
                read_only: true,
            })
            .await
            .expect("read pipeline is allowed on read-only requests");
        assert_eq!(page.documents.len(), 10);
        assert!(page.has_more);
    }

    #[tokio::test]
    async fn insert_replace_delete_roundtrip_and_guards() {
        let read_only = connect(true).await;
        let error = read_only
            .insert_document("shop", "customers", "not json")
            .await
            .expect_err("read-only insert");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );
        let error = read_only
            .replace_document("shop", "customers", "not json", "not json")
            .await
            .expect_err("read-only replace");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );
        let error = read_only
            .delete_document("shop", "customers", "not json")
            .await
            .expect_err("read-only delete");
        assert!(
            matches!(error, CoreError::ReadOnlyViolation(_)),
            "{error:?}"
        );

        let provider = connect(false).await;
        let id = provider
            .insert_document(
                "shop",
                "customers",
                r#"{"name":"Test User","tier":"gold","tags":["new"]}"#,
            )
            .await
            .expect("insert");
        assert!(id.starts_with(r#"{"$oid":"#), "{id}");

        let page = provider
            .find_documents(DocumentFindRequest {
                filter: Some(r#"{"name":"Test User"}"#.to_string()),
                ..find_request(None)
            })
            .await
            .unwrap();
        assert_eq!(page.documents.len(), 1);
        let row_id = page.documents[0].id.clone().expect("inserted _id");

        provider
            .replace_document(
                "shop",
                "customers",
                &row_id,
                r#"{"name":"Updated User","tier":"silver"}"#,
            )
            .await
            .expect("replace adds missing _id");
        let page = provider
            .find_documents(DocumentFindRequest {
                filter: Some(r#"{"name":"Updated User"}"#.to_string()),
                ..find_request(None)
            })
            .await
            .unwrap();
        assert_eq!(page.documents.len(), 1);
        assert!(page.documents[0].canonical.contains("Updated User"));
        assert!(page.documents[0].canonical.contains(r#""_id""#));

        let error = provider
            .replace_document(
                "shop",
                "customers",
                &row_id,
                r#"{"_id":{"$oid":"507f1f77bcf86cd799439099"},"name":"Mismatch"}"#,
            )
            .await
            .expect_err("mismatched _id");
        assert!(matches!(error, CoreError::Query(_)), "{error:?}");

        assert!(
            provider
                .delete_document("shop", "customers", &row_id)
                .await
                .unwrap()
        );
        assert!(
            !provider
                .delete_document("shop", "customers", &row_id)
                .await
                .unwrap()
        );
    }

    #[test]
    fn simple_regex_engine_supports_anchors_classes_and_quantifiers() {
        assert!(simple_regex_match("^ayla@", false, "ayla@shop.test").unwrap());
        assert!(!simple_regex_match("^ayla@", false, "bora@shop.test").unwrap());
        assert!(simple_regex_match("shop\\.test$", false, "ayla@shop.test").unwrap());
        assert!(simple_regex_match("[a-z]+[0-9]{0,}", false, "abc").is_err());
        assert!(simple_regex_match("^[a-z]+$", false, "abcdef").unwrap());
        assert!(simple_regex_match("a+b*c?", false, "aaab").unwrap());
        assert!(simple_regex_match("^\\d{2}$", false, "12").is_err());
        assert!(simple_regex_match("^\\w+$", false, "user_1").unwrap());
        assert!(simple_regex_match("^gold$", true, "GOLD").unwrap());
    }
}
