use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use kestrel_core::{
    AgentEvent, AgentFocus, AgentLimits, AgentOutcome, AgentPolicy, AgentRequest, AgentScope,
    ApprovalDecision, ApprovalKind, ApprovalPreview, AuthMethod, BuildCommit, BuildDetails,
    BuildParameter, BuildStatus, BuildSummary, CellValue, ChatRole, ChatTurn, CiCdProvider,
    CollectionIndexInfo, CollectionRef, CollectionType, ColumnMeta, ConnectionProfile,
    ConnectionProvider, CoreError, CoreResult, Dialect, DocumentAggregateRequest,
    DocumentFindRequest, DocumentPage, DocumentProvider, DocumentRow, Environment, Evidence,
    ExchangeInfo, ExplainMode, ExplainRequest, InMemorySecretStore, JobSummary, KeyScanPage,
    KeyValueProvider, KvDatabase, KvTtl, KvValue, LogLine, LogRequest, LogStreamProvider,
    LogTarget, NodeId, NodeKind, ObjectColumn, ObjectData, ObjectDetails, ObjectEntry,
    ObjectStorageProvider, PeekedMessage, PlanCost, PlanFormat, PlanNode, PlanRows,
    ProviderFactory, ProviderRegistry, PublishOutcome, PublishRequest, QueryRequest,
    QueueBindingInfo, QueueConsumerInfo, QueueDetails, QueueInfo, QueueProvider, ResourceDetail,
    ResourceKind, ResourceProvider, ResourceRef, ResourceSummary, ScopedConnection, SecretKey,
    SecretStore, ServiceKind, SqlProvider, SqlVerification, StatusLevel, TableRef, TabularResult,
    ToolCallingSupport, TriggerOutcome,
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::run_agent;
use crate::client::{ChatResponse, ChatTransport, DeltaCallback, ToolCallRequest};

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type ExecuteHook = Arc<dyn Fn(QueryRequest) -> BoxFuture<CoreResult<TabularResult>> + Send + Sync>;
type ExplainHook =
    Arc<dyn Fn(ExplainRequest) -> CoreResult<kestrel_core::ExecutionPlan> + Send + Sync>;

#[derive(Clone)]
struct FakeSqlConfig {
    databases: Vec<String>,
    tables: Vec<TableRef>,
    details: HashMap<String, ObjectDetails>,
    execute_hook: ExecuteHook,
    explain_hook: ExplainHook,
    connect_delay: Duration,
    connect_error: Option<String>,
}

impl FakeSqlConfig {
    fn new(dialect: Dialect) -> Self {
        let plan = Arc::new(ok_plan(dialect));
        Self {
            databases: vec!["app".to_string(), "analytics".to_string()],
            tables: Vec::new(),
            details: HashMap::new(),
            execute_hook: Arc::new(|_request| Box::pin(async { Ok(TabularResult::empty()) })),
            explain_hook: Arc::new(move |_request| Ok((*plan).clone())),
            connect_delay: Duration::ZERO,
            connect_error: None,
        }
    }
}

struct FakeSqlShared {
    config: FakeSqlConfig,
    connected_profiles: Mutex<Vec<ConnectionProfile>>,
    executed: Mutex<Vec<QueryRequest>>,
    explained: Mutex<Vec<ExplainRequest>>,
    disconnects: AtomicUsize,
}

struct FakeDb {
    id: Uuid,
    kind: ServiceKind,
    read_only: bool,
    shared: Arc<FakeSqlShared>,
}

#[async_trait]
impl ConnectionProvider for FakeDb {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        self.kind
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    async fn test_connection(&self) -> CoreResult<()> {
        Ok(())
    }

    async fn disconnect(&self) -> CoreResult<()> {
        self.shared.disconnects.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn as_sql(self: Arc<Self>) -> Option<Arc<dyn SqlProvider>> {
        Some(self)
    }
}

#[async_trait]
impl SqlProvider for FakeDb {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        Ok(self.shared.config.databases.clone())
    }

    async fn list_tables(&self, _schema: Option<&str>) -> CoreResult<Vec<TableRef>> {
        Ok(self.shared.config.tables.clone())
    }

    async fn describe_table(&self, _table: &TableRef) -> CoreResult<Vec<ColumnMeta>> {
        Ok(Vec::new())
    }

    async fn describe_object(&self, name: &str) -> CoreResult<ObjectDetails> {
        self.shared
            .config
            .details
            .get(name)
            .cloned()
            .ok_or_else(|| CoreError::Query(format!("Object not found: {name}")))
    }

    async fn execute(&self, request: QueryRequest) -> CoreResult<TabularResult> {
        let hook = self.shared.config.execute_hook.clone();
        self.shared.executed.lock().unwrap().push(request.clone());
        hook(request).await
    }

    async fn explain(&self, request: ExplainRequest) -> CoreResult<kestrel_core::ExecutionPlan> {
        let hook = self.shared.config.explain_hook.clone();
        self.shared.explained.lock().unwrap().push(request.clone());
        hook(request)
    }
}

struct FakeFactory {
    kind: ServiceKind,
    shared: Arc<FakeSqlShared>,
}

#[async_trait]
impl ProviderFactory for FakeFactory {
    fn kind(&self) -> ServiceKind {
        self.kind
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        if !self.shared.config.connect_delay.is_zero() {
            tokio::time::sleep(self.shared.config.connect_delay).await;
        }
        if let Some(message) = &self.shared.config.connect_error {
            return Err(CoreError::Connection(message.clone()));
        }
        self.shared
            .connected_profiles
            .lock()
            .unwrap()
            .push(profile.clone());
        Ok(Arc::new(FakeDb {
            id: profile.id,
            kind: profile.kind,
            read_only: profile.read_only,
            shared: self.shared.clone(),
        }))
    }
}

fn ok_plan(dialect: Dialect) -> kestrel_core::ExecutionPlan {
    kestrel_core::ExecutionPlan {
        mode: ExplainMode::Estimated,
        dialect,
        nodes: vec![PlanNode {
            id: NodeId(0),
            parent: None,
            children: Vec::new(),
            depth: 0,
            kind: NodeKind::Operator,
            operator: "Seq Scan".to_string(),
            logical_op: None,
            schema: Some("public".to_string()),
            relation: Some("players".to_string()),
            index: None,
            alias: None,
            parallel: false,
            cost: PlanCost {
                startup: Some(0.0),
                total: Some(10.0),
                exclusive: Some(10.0),
                pct: 100.0,
            },
            rows: PlanRows {
                estimated: 10.0,
                estimated_total: 10.0,
                ..PlanRows::default()
            },
            time: None,
            io: None,
            details: Vec::new(),
            warnings: Vec::new(),
        }],
        roots: vec![NodeId(0)],
        total_cost: Some(10.0),
        execution_ms: None,
        planning_ms: None,
        warnings: Vec::new(),
        bottlenecks: Vec::new(),
        missing_indexes: Vec::new(),
        raw_plan: "[]".to_string(),
        raw_format: PlanFormat::Json,
        parse_error: None,
    }
}

fn players_details() -> ObjectDetails {
    ObjectDetails {
        schema: "public".to_string(),
        name: "players".to_string(),
        kind: "table".to_string(),
        columns: vec![
            ObjectColumn {
                name: "id".to_string(),
                sql_type: "integer".to_string(),
                nullable: false,
                default: None,
                identity: false,
                is_pk: true,
            },
            ObjectColumn {
                name: "name".to_string(),
                sql_type: "text".to_string(),
                nullable: false,
                default: None,
                identity: false,
                is_pk: false,
            },
            ObjectColumn {
                name: "score".to_string(),
                sql_type: "integer".to_string(),
                nullable: true,
                default: None,
                identity: false,
                is_pk: false,
            },
        ],
        indexes: Vec::new(),
        foreign_keys: Vec::new(),
        referenced_by: Vec::new(),
        row_estimate: Some(42),
        triggers: Vec::new(),
    }
}

fn table(schema: &str, name: &str) -> TableRef {
    TableRef {
        schema: Some(schema.to_string()),
        name: name.to_string(),
        kind: "table".to_string(),
        row_estimate: None,
    }
}

#[derive(Clone)]
struct RecordedChat {
    messages: Vec<Value>,
    tools: Vec<Value>,
    tool_choice: Option<Value>,
}

struct TransportInner {
    chats: VecDeque<ChatResponse>,
    chat_deltas: VecDeque<Vec<String>>,
    chat_errors: VecDeque<CoreError>,
    texts: VecDeque<String>,
    recorded_chats: Vec<RecordedChat>,
    recorded_texts: Vec<Vec<Value>>,
}

struct FakeTransport {
    inner: Mutex<TransportInner>,
}

impl FakeTransport {
    fn chats(responses: Vec<ChatResponse>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(TransportInner {
                chats: responses.into(),
                chat_deltas: VecDeque::new(),
                chat_errors: VecDeque::new(),
                texts: VecDeque::new(),
                recorded_chats: Vec::new(),
                recorded_texts: Vec::new(),
            }),
        })
    }

    fn chats_with_deltas(script: Vec<(ChatResponse, Vec<&str>)>) -> Arc<Self> {
        let mut chats = VecDeque::new();
        let mut chat_deltas = VecDeque::new();
        for (response, deltas) in script {
            chats.push_back(response);
            chat_deltas.push_back(deltas.into_iter().map(str::to_string).collect());
        }
        Arc::new(Self {
            inner: Mutex::new(TransportInner {
                chats,
                chat_deltas,
                chat_errors: VecDeque::new(),
                texts: VecDeque::new(),
                recorded_chats: Vec::new(),
                recorded_texts: Vec::new(),
            }),
        })
    }

    fn chat_error(error: CoreError, texts: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(TransportInner {
                chats: VecDeque::new(),
                chat_deltas: VecDeque::new(),
                chat_errors: VecDeque::from([error]),
                texts: texts.iter().map(|text| (*text).to_string()).collect(),
                recorded_chats: Vec::new(),
                recorded_texts: Vec::new(),
            }),
        })
    }

    fn texts(responses: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(TransportInner {
                chats: VecDeque::new(),
                chat_deltas: VecDeque::new(),
                chat_errors: VecDeque::new(),
                texts: responses.iter().map(|text| (*text).to_string()).collect(),
                recorded_chats: Vec::new(),
                recorded_texts: Vec::new(),
            }),
        })
    }

    fn recorded_chats(&self) -> Vec<RecordedChat> {
        self.inner.lock().unwrap().recorded_chats.clone()
    }

    fn recorded_texts(&self) -> Vec<Vec<Value>> {
        self.inner.lock().unwrap().recorded_texts.clone()
    }
}

#[async_trait]
impl ChatTransport for FakeTransport {
    async fn complete_text(
        &self,
        messages: Vec<Value>,
        cancel: CancellationToken,
    ) -> CoreResult<String> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let mut inner = self.inner.lock().unwrap();
        inner.recorded_texts.push(messages);
        inner
            .texts
            .pop_front()
            .ok_or_else(|| CoreError::Provider("no scripted text response".to_string()))
    }

    async fn complete_chat(
        &self,
        messages: Vec<Value>,
        tools: Vec<Value>,
        tool_choice: Option<Value>,
        on_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> CoreResult<ChatResponse> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let (response, deltas) = {
            let mut inner = self.inner.lock().unwrap();
            inner.recorded_chats.push(RecordedChat {
                messages,
                tools,
                tool_choice,
            });
            if let Some(err) = inner.chat_errors.pop_front() {
                return Err(err);
            }
            let response = inner
                .chats
                .pop_front()
                .ok_or_else(|| CoreError::Provider("no scripted chat response".to_string()))?;
            let deltas = inner.chat_deltas.pop_front().unwrap_or_default();
            (response, deltas)
        };
        if let Some(callback) = on_delta {
            for delta in deltas {
                callback(&delta);
            }
        }
        Ok(response)
    }
}

fn assistant_text(content: &str) -> ChatResponse {
    ChatResponse {
        message: json!({ "role": "assistant", "content": content }),
        content: content.to_string(),
        tool_calls: Vec::new(),
    }
}

fn assistant_tools(calls: &[(&str, &str, Value)]) -> ChatResponse {
    let tool_calls_json = calls
        .iter()
        .map(|(id, name, args)| {
            json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": args.to_string(),
                }
            })
        })
        .collect::<Vec<_>>();
    let message = json!({
        "role": "assistant",
        "content": null,
        "tool_calls": tool_calls_json,
    });
    let tool_calls = calls
        .iter()
        .map(|(id, name, args)| ToolCallRequest {
            id: (*id).to_string(),
            name: (*name).to_string(),
            arguments: args.to_string(),
        })
        .collect();
    ChatResponse {
        message,
        content: String::new(),
        tool_calls,
    }
}

fn scope_and_registry(
    environment: Environment,
    kind: ServiceKind,
    config: FakeSqlConfig,
) -> (AgentScope, Arc<ProviderRegistry>, Arc<FakeSqlShared>) {
    let shared = Arc::new(FakeSqlShared {
        config,
        connected_profiles: Mutex::new(Vec::new()),
        executed: Mutex::new(Vec::new()),
        explained: Mutex::new(Vec::new()),
        disconnects: AtomicUsize::new(0),
    });
    let registry = Arc::new(ProviderRegistry::new());
    registry.register(Arc::new(FakeFactory {
        kind,
        shared: shared.clone(),
    }));
    let profile = ConnectionProfile::new(
        format!("{} Players", environment.label()),
        kind,
        environment,
        "db.internal",
        AuthMethod::Credentials {
            username: "app_user".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        },
    );
    let scope = AgentScope {
        environment,
        active: Some(profile.id),
        connections: vec![ScopedConnection {
            alias: "c1".to_string(),
            profile,
            database: Some("app".to_string()),
        }],
    };
    (scope, registry, shared)
}

fn make_request(prompt: &str, scope: AgentScope, registry: Arc<ProviderRegistry>) -> AgentRequest {
    AgentRequest {
        history: vec![
            ChatTurn {
                role: ChatRole::User,
                text: "Earlier question".to_string(),
            },
            ChatTurn {
                role: ChatRole::Assistant,
                text: "Earlier answer".to_string(),
            },
        ],
        prompt: prompt.to_string(),
        focus: None,
        scope,
        // Most agent tests exercise row-returning tools; opt in explicitly. Safe-by-default
        // behavior is covered separately.
        policy: AgentPolicy {
            never_send_row_values: false,
            ..AgentPolicy::default()
        },
        limits: AgentLimits::default(),
        providers: registry,
        secrets: Arc::new(InMemorySecretStore::new()),
    }
}

async fn run_with_events(
    transport: Arc<FakeTransport>,
    request: AgentRequest,
    tool_calling: ToolCallingSupport,
) -> (CoreResult<AgentOutcome>, Vec<AgentEvent>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let result = run_agent(
        transport,
        request,
        tool_calling,
        tx,
        CancellationToken::new(),
    )
    .await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    (result, events)
}

fn finished_events(events: &[AgentEvent]) -> Vec<(String, Evidence)> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolFinished {
                call_id, evidence, ..
            } => Some((call_id.clone(), evidence.clone())),
            _ => None,
        })
        .collect()
}

fn failed_messages(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolFailed { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

fn text_deltas(events: &[AgentEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TextDelta(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn multi_step_search_describe_propose_and_final_answer() {
    let execute_hook: ExecuteHook = Arc::new(|request| {
        Box::pin(async move {
            if request
                .sql
                .to_ascii_lowercase()
                .contains("information_schema.columns")
            {
                Ok(TabularResult::new(
                    vec![
                        ColumnMeta::new("table_schema"),
                        ColumnMeta::new("table_name"),
                        ColumnMeta::new("column_name"),
                        ColumnMeta::new("data_type"),
                    ],
                    vec![vec![
                        CellValue::text("public"),
                        CellValue::text("players"),
                        CellValue::text("score"),
                        CellValue::text("integer"),
                    ]],
                ))
            } else {
                Ok(TabularResult::empty())
            }
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.tables = vec![table("public", "players")];
    config
        .details
        .insert("public.players".to_string(), players_details());
    config.execute_hook = execute_hook;
    let (scope, registry, shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let profile_id = scope.connections[0].profile.id;

    let mut first = assistant_tools(&[(
        "call_1",
        "sql_search_schema",
        json!({"connection": "c1", "terms": ["player", "score"]}),
    )]);
    first.message["reasoning_content"] = json!("vendor chain of thought");
    let transport = FakeTransport::chats(vec![
        first,
        assistant_tools(&[(
            "call_2",
            "sql_describe",
            json!({"connection": "c1", "objects": ["public.players"]}),
        )]),
        assistant_tools(&[(
            "call_3",
            "sql_propose",
            json!({
                "connection": "c1",
                "sql": "SELECT name, score FROM public.players ORDER BY score DESC LIMIT 10",
                "explanation": "Top 10 players by score"
            }),
        )]),
        assistant_text("The top players query is ready [E1][E2][E3]."),
    ]);
    let request = make_request("Show top players", scope, registry);
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(
        outcome.final_text,
        "The top players query is ready [E1][E2][E3]."
    );
    assert_eq!(outcome.iterations, 4);
    assert_eq!(outcome.tool_calls, 3);
    assert_eq!(outcome.evidence.len(), 3);
    assert_eq!(outcome.evidence[0].id, "E1");
    assert!(outcome.evidence[0].body.contains("public.players (table)"));
    assert!(
        outcome.evidence[0]
            .body
            .contains("public.players.score integer")
    );
    assert!(
        outcome.evidence[1]
            .body
            .contains("public.players (table, rows~42)")
    );
    assert!(outcome.evidence[1].body.contains("id integer PK NOT NULL"));
    assert!(outcome.evidence[2].body.contains("verification succeeded"));
    assert_eq!(outcome.proposals.len(), 1);
    let proposal = &outcome.proposals[0];
    assert_eq!(proposal.connection, profile_id);
    assert_eq!(proposal.database.as_deref(), Some("app"));
    assert_eq!(proposal.dialect, Dialect::Postgres);
    assert_eq!(proposal.verification, SqlVerification::Verified);

    let finished = finished_events(&events);
    assert_eq!(finished.len(), 3);
    assert_eq!(finished[0].0, "call_1");
    assert_eq!(finished[1].0, "call_2");
    assert_eq!(finished[2].0, "call_3");
    let proposed_events = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::SqlProposed(_)))
        .count();
    assert_eq!(proposed_events, 1);
    assert_eq!(
        text_deltas(&events),
        vec!["The top players query is ready [E1][E2][E3]."]
    );

    let chats = transport.recorded_chats();
    assert_eq!(chats.len(), 4);
    let tool_names = chats[0]
        .tools
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(tool_names.contains(&"list_connections".to_string()));
    assert!(tool_names.contains(&"sql_search_schema".to_string()));
    assert!(tool_names.contains(&"sql_describe".to_string()));
    assert!(tool_names.contains(&"sql_probe".to_string()));
    assert!(tool_names.contains(&"sql_propose".to_string()));
    assert_eq!(chats[0].messages[1]["content"], "Earlier question");
    assert_eq!(chats[0].messages[2]["content"], "Earlier answer");
    assert_eq!(chats[0].messages[3]["content"], "Show top players");
    assert!(
        chats[1]
            .messages
            .iter()
            .any(|message| message["reasoning_content"] == "vendor chain of thought"),
        "assistant message must be replayed verbatim with vendor fields"
    );

    let connected = shared.connected_profiles.lock().unwrap();
    assert_eq!(
        connected.len(),
        1,
        "sessions must be cached across tool calls"
    );
    assert!(
        connected[0].read_only,
        "agent sessions must always be read-only"
    );
    assert_eq!(connected[0].database.as_deref(), Some("app"));
    let explained = shared.explained.lock().unwrap();
    assert_eq!(explained.len(), 1);
    assert_eq!(explained[0].mode, ExplainMode::Estimated);
    assert!(explained[0].sql.contains("ORDER BY score DESC"));
    assert!(shared.disconnects.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn sql_propose_self_repairs_after_estimated_plan_error() {
    let explain_calls = Arc::new(Mutex::new(Vec::new()));
    let calls = explain_calls.clone();
    let explain_hook: ExplainHook = Arc::new(move |request: ExplainRequest| {
        calls.lock().unwrap().push(request.sql.clone());
        if request.sql.contains("scroe") {
            Err(CoreError::Query(
                "column \"scroe\" does not exist".to_string(),
            ))
        } else {
            Ok(ok_plan(Dialect::Postgres))
        }
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.explain_hook = explain_hook;
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_propose",
            json!({
                "connection": "c1",
                "sql": "SELECT scroe FROM public.players",
                "explanation": "Bad column"
            }),
        )]),
        assistant_tools(&[(
            "call_2",
            "sql_propose",
            json!({
                "connection": "c1",
                "sql": "SELECT score FROM public.players",
                "explanation": "Fixed column"
            }),
        )]),
        assistant_text("Here is the corrected query [E1]."),
    ]);
    let request = make_request("Get player scores", scope, registry);
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(outcome.iterations, 3);
    assert_eq!(outcome.tool_calls, 2);
    assert_eq!(outcome.evidence.len(), 1);
    assert_eq!(outcome.evidence[0].id, "E1");
    assert_eq!(outcome.proposals.len(), 1);
    assert_eq!(outcome.proposals[0].sql, "SELECT score FROM public.players");
    assert_eq!(outcome.proposals[0].verification, SqlVerification::Verified);
    assert_eq!(outcome.final_text, "Here is the corrected query [E1].");

    assert_eq!(failed_messages(&events).len(), 1);
    assert!(failed_messages(&events)[0].contains("scroe"));
    assert_eq!(finished_events(&events).len(), 1);
    assert_eq!(finished_events(&events)[0].0, "call_2");

    let chats = transport.recorded_chats();
    assert_eq!(chats.len(), 3);
    let first_error_tool_message = chats[1]
        .messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .expect("tool error must be returned to the model");
    let error_content = first_error_tool_message["content"].as_str().unwrap();
    assert!(error_content.contains("does not exist"), "{error_content}");
    assert_eq!(explain_calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn showplan_permission_error_marks_proposal_unverified() {
    let explain_hook: ExplainHook = Arc::new(|_request| {
        Err(CoreError::Query(
            "SQL Server denied access to the execution plan: SHOWPLAN permission is required \
             (SQL Server error 262)"
                .to_string(),
        ))
    });
    let mut config = FakeSqlConfig::new(Dialect::TSql);
    config.explain_hook = explain_hook;
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Test, ServiceKind::Mssql, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_propose",
            json!({
                "connection": "c1",
                "sql": "SELECT TOP (10) [name] FROM [dbo].[players]",
                "explanation": "Top ten names"
            }),
        )]),
        assistant_text("Proposed without plan verification [E1]."),
    ]);
    let request = make_request("Top ten names", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(outcome.proposals.len(), 1);
    let proposal = &outcome.proposals[0];
    assert_eq!(proposal.dialect, Dialect::TSql);
    match &proposal.verification {
        SqlVerification::Unverified(reason) => {
            assert!(reason.contains("SHOWPLAN"), "{reason}");
        }
        other => panic!("expected unverified proposal, got {other:?}"),
    }
    assert_eq!(outcome.evidence.len(), 1);
    assert!(
        outcome.evidence[0]
            .body
            .contains("without execution-plan verification")
    );
    assert_eq!(finished_events(&events).len(), 1);
    assert!(failed_messages(&events).is_empty());
}

#[tokio::test]
async fn prod_sql_probe_waits_for_approval_and_runs_on_once() {
    let executed_count = Arc::new(AtomicUsize::new(0));
    let count = executed_count.clone();
    let execute_hook: ExecuteHook = Arc::new(move |_request| {
        let count = count.clone();
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(TabularResult::new(
                vec![ColumnMeta::new("id"), ColumnMeta::new("name")],
                vec![vec![CellValue::Int(1), CellValue::text("Alice")]],
            ))
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, shared) =
        scope_and_registry(Environment::Prod, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({
                "connection": "c1",
                "sql": "SELECT id, name FROM public.players LIMIT 5",
                "purpose": "verify sample rows"
            }),
        )]),
        assistant_text("Probe returned Alice [E1]."),
    ]);
    let request = make_request("Who are the players?", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport.clone(),
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));

    let mut seen_events = Vec::new();
    let (call_id, preview, reply) = loop {
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("approval event must arrive")
            .expect("event channel open");
        match event {
            AgentEvent::ApprovalRequired {
                call_id,
                preview,
                reply,
            } => break (call_id, preview, reply),
            other => seen_events.push(other),
        }
    };

    assert_eq!(call_id, "call_1");
    assert_eq!(
        preview.sql.as_deref(),
        Some("SELECT id, name FROM public.players LIMIT 5")
    );
    assert_eq!(preview.connection_name, "Prod Players");
    assert_eq!(preview.environment, Environment::Prod);
    assert!(preview.title.contains("Prod"));
    assert!(preview.detail.contains("verify sample rows"));
    assert!(preview.detail.contains("Database: app"));
    assert_eq!(
        executed_count.load(Ordering::SeqCst),
        0,
        "probe must not execute before approval"
    );

    reply.send(ApprovalDecision::Once).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("agent must finish after approval")
        .unwrap()
        .unwrap();
    while let Ok(event) = rx.try_recv() {
        seen_events.push(event);
    }

    assert_eq!(executed_count.load(Ordering::SeqCst), 1);
    assert_eq!(outcome.final_text, "Probe returned Alice [E1].");
    assert_eq!(outcome.iterations, 2);
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.evidence.len(), 1);
    assert!(outcome.evidence[0].body.contains("Alice"));
    assert!(outcome.proposals.is_empty());
    assert_eq!(finished_events(&seen_events).len(), 1);
    assert!(failed_messages(&seen_events).is_empty());

    let executed = shared.executed.lock().unwrap();
    assert_eq!(executed.len(), 1);
    assert!(executed[0].read_only);
    assert_eq!(executed[0].max_rows, Some(20));
    assert_eq!(executed[0].timeout, Some(Duration::from_secs(10)));
    assert!(executed[0].cancel.is_some());
    assert_eq!(
        executed[0].sql,
        "SELECT id, name FROM public.players LIMIT 5"
    );
    let chats = transport.recorded_chats();
    let tool_message = chats[1]
        .messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert!(tool_message["content"].as_str().unwrap().contains("Alice"));
}

#[tokio::test]
async fn prod_sql_probe_denied_skips_execution() {
    let executed_count = Arc::new(AtomicUsize::new(0));
    let count = executed_count.clone();
    let execute_hook: ExecuteHook = Arc::new(move |_request| {
        let count = count.clone();
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(TabularResult::empty())
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, shared) =
        scope_and_registry(Environment::Prod, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({
                "connection": "c1",
                "sql": "SELECT id FROM public.players",
                "purpose": "check count"
            }),
        )]),
        assistant_text("Approval was denied; no rows were inspected."),
    ]);
    let request = make_request("Check players", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport.clone(),
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));

    let mut seen_events = Vec::new();
    let reply = loop {
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("approval event must arrive")
            .expect("event channel open");
        match event {
            AgentEvent::ApprovalRequired { reply, .. } => break reply,
            other => seen_events.push(other),
        }
    };
    reply.send(ApprovalDecision::Deny).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("agent must finish after denial")
        .unwrap()
        .unwrap();
    while let Ok(event) = rx.try_recv() {
        seen_events.push(event);
    }

    assert_eq!(executed_count.load(Ordering::SeqCst), 0);
    assert!(shared.executed.lock().unwrap().is_empty());
    assert_eq!(
        outcome.final_text,
        "Approval was denied; no rows were inspected."
    );
    assert!(outcome.evidence.is_empty());
    assert_eq!(outcome.tool_calls, 1);
    assert!(finished_events(&seen_events).is_empty());
    let failures = failed_messages(&seen_events);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("denied"), "{}", failures[0]);
    let chats = transport.recorded_chats();
    let tool_message = chats[1]
        .messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert!(tool_message["content"].as_str().unwrap().contains("denied"));
}

#[tokio::test]
async fn default_policy_blocks_probe_without_requesting_approval() {
    let executed_count = Arc::new(AtomicUsize::new(0));
    let count = executed_count.clone();
    let execute_hook: ExecuteHook = Arc::new(move |_request| {
        let count = count.clone();
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(TabularResult::empty())
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Prod, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({
                "connection": "c1",
                "sql": "SELECT id FROM public.players",
                "purpose": "check count"
            }),
        )]),
        assistant_text("Row probes are disabled by policy."),
    ]);
    let mut request = make_request("Check players", scope, registry);
    request.policy = AgentPolicy::default();
    assert!(request.policy.never_send_row_values);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(executed_count.load(Ordering::SeqCst), 0);
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].contains("never send row values"),
        "{}",
        failures[0]
    );
    assert_eq!(outcome.final_text, "Row probes are disabled by policy.");
    assert!(outcome.evidence.is_empty());
}

#[tokio::test]
async fn cancellation_stops_in_flight_probe_cleanly() {
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(AtomicBool::new(false));
    let started_hook = started.clone();
    let cancelled_hook = cancelled.clone();
    let execute_hook: ExecuteHook = Arc::new(move |request| {
        let started = started_hook.clone();
        let cancelled = cancelled_hook.clone();
        Box::pin(async move {
            started.notify_one();
            if let Some(token) = request.cancel {
                tokio::select! {
                    _ = token.cancelled() => {
                        cancelled.store(true, Ordering::SeqCst);
                        Err(CoreError::Cancelled)
                    }
                    _ = tokio::time::sleep(Duration::from_secs(5)) => Ok(TabularResult::empty()),
                }
            } else {
                Ok(TabularResult::empty())
            }
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({
                "connection": "c1",
                "sql": "SELECT id FROM public.players",
                "purpose": "long probe"
            }),
        )]),
        assistant_text("should not be reached"),
    ]);
    let request = make_request("Run a probe", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Native,
        tx,
        cancel.clone(),
    ));

    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("probe must start");
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("cancellation must complete promptly")
        .unwrap();
    assert!(matches!(result, Err(CoreError::Cancelled)));
    assert!(
        cancelled.load(Ordering::SeqCst),
        "provider must observe cancellation through its query token"
    );

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    assert!(finished_events(&events).is_empty());
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolStarted { .. }))
    );
    assert!(shared.disconnects.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn iteration_limit_forces_final_call_with_tool_choice_none() {
    let config = FakeSqlConfig::new(Dialect::Postgres);
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[("call_1", "list_connections", json!({}))]),
        assistant_text("Final summary from evidence [E1]."),
    ]);
    let mut request = make_request("What connections are available?", scope, registry);
    request.limits.max_iterations = 1;
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(outcome.iterations, 2);
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.final_text, "Final summary from evidence [E1].");
    assert_eq!(outcome.evidence.len(), 1);
    let chats = transport.recorded_chats();
    assert_eq!(chats.len(), 2);
    assert_eq!(chats[1].tool_choice, Some(json!("none")));
    assert_eq!(
        text_deltas(&events),
        vec!["Final summary from evidence [E1]."]
    );
}

#[tokio::test]
async fn total_tool_context_budget_shrinks_oldest_results_to_stubs() {
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = Arc::new(|_request| {
        Box::pin(async {
            Ok(TabularResult::new(
                vec![ColumnMeta::new("payload")],
                vec![vec![CellValue::text("x".repeat(300))]],
            ))
        })
    });
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({"connection": "c1", "sql": "SELECT payload FROM public.players", "purpose": "first"}),
        )]),
        assistant_tools(&[(
            "call_2",
            "sql_probe",
            json!({"connection": "c1", "sql": "SELECT payload FROM public.players", "purpose": "second"}),
        )]),
        assistant_text("Final answer."),
    ]);
    let mut request = make_request("Inspect payloads", scope, registry);
    request.limits.max_tool_result_bytes = 400;
    request.limits.max_total_tool_context_bytes = 420;
    let (result, _events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 2);

    let chats = transport.recorded_chats();
    let final_messages = &chats[2].messages;
    let tool_messages = final_messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(tool_messages.len(), 2);
    let first = tool_messages[0]["content"].as_str().unwrap();
    let second = tool_messages[1]["content"].as_str().unwrap();
    assert!(first.contains("older tool result omitted"), "{first}");
    assert!(!first.contains("xxxx"), "{first}");
    assert!(second.contains("xxxx"), "newest result must stay intact");
}

#[tokio::test]
async fn tool_results_are_redacted_before_model_and_evidence() {
    let execute_hook: ExecuteHook = Arc::new(|_request| {
        Box::pin(async {
            Ok(TabularResult::new(
                vec![ColumnMeta::new("data")],
                vec![vec![CellValue::text(
                    "password=hunter2 Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig",
                )]],
            ))
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({"connection": "c1", "sql": "SELECT data FROM public.players", "purpose": "inspect"}),
        )]),
        assistant_text("Done [E1]."),
    ]);
    let request = make_request("Inspect data", scope, registry);
    let (result, _events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert!(!outcome.evidence[0].body.contains("hunter2"));
    assert!(!outcome.evidence[0].body.contains("eyJhbGciOiJIUzI1NiJ9"));
    assert!(outcome.evidence[0].body.contains("[REDACTED]"));

    let chats = transport.recorded_chats();
    let tool_message = chats[1]
        .messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let content = tool_message["content"].as_str().unwrap();
    assert!(!content.contains("hunter2"));
    assert!(!content.contains("eyJhbGciOiJIUzI1NiJ9"));
}

#[tokio::test]
async fn unsupported_tool_calling_uses_sql_only_fallback() {
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.tables = vec![
        table("public", "players"),
        table("public", "orders"),
        table("public", "audit_logs"),
    ];
    config
        .details
        .insert("public.players".to_string(), players_details());
    let mut orders = players_details();
    orders.name = "orders".to_string();
    config.details.insert("public.orders".to_string(), orders);
    let (scope, registry, shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::texts(&["```sql\nSELECT * FROM public.players;\n```"]);
    let request = make_request("Show player scores", scope, registry);
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Unsupported).await;
    let outcome = result.unwrap();

    assert_eq!(outcome.iterations, 1);
    assert_eq!(outcome.tool_calls, 0);
    assert!(outcome.proposals.is_empty());
    assert!(outcome.evidence.is_empty());
    assert!(outcome.final_text.contains("SELECT * FROM public.players"));
    assert!(transport.recorded_chats().is_empty());
    let text_calls = transport.recorded_texts();
    assert_eq!(text_calls.len(), 1);
    let system = text_calls[0][0]["content"].as_str().unwrap();
    assert!(system.contains("SQL-only mode"));
    assert!(system.contains("public.players"));
    assert!(system.contains("public.orders"));
    assert!(shared.executed.lock().unwrap().is_empty());
    let connected = shared.connected_profiles.lock().unwrap();
    assert!(connected.iter().all(|profile| profile.read_only));
    assert!(finished_events(&events).is_empty());
    assert_eq!(
        text_deltas(&events),
        vec!["```sql\nSELECT * FROM public.players;\n```"]
    );
}

#[tokio::test]
async fn approval_wait_is_excluded_from_tool_and_run_timeouts() {
    let execute_hook: ExecuteHook = Arc::new(|_request| {
        Box::pin(async {
            Ok(TabularResult::new(
                vec![ColumnMeta::new("id")],
                vec![vec![CellValue::Int(1)]],
            ))
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Prod, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({
                "connection": "c1",
                "sql": "SELECT id FROM public.players LIMIT 1",
                "purpose": "verify timeout exclusion"
            }),
        )]),
        assistant_text("Probe succeeded after review [E1]."),
    ]);
    let mut request = make_request("Check a prod row", scope, registry);
    request.limits.tool_timeout = Duration::from_millis(150);
    request.limits.run_timeout = Duration::from_millis(300);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));

    let (reply, preview_sql) = loop {
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("approval event must arrive")
            .expect("event channel open");
        if let AgentEvent::ApprovalRequired { preview, reply, .. } = event {
            break (reply, preview.sql);
        }
    };
    assert_eq!(
        preview_sql.as_deref(),
        Some("SELECT id FROM public.players LIMIT 1")
    );
    tokio::time::sleep(Duration::from_millis(450)).await;
    reply.send(ApprovalDecision::Once).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("approval wait must not consume tool/run timeouts")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.final_text, "Probe succeeded after review [E1].");
    assert_eq!(outcome.evidence.len(), 1);
}

#[tokio::test]
async fn parallel_prod_probes_serialize_approval_and_recheck_conversation_grant() {
    let executed_count = Arc::new(AtomicUsize::new(0));
    let count = executed_count.clone();
    let execute_hook: ExecuteHook = Arc::new(move |_request| {
        let count = count.clone();
        Box::pin(async move {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(TabularResult::new(
                vec![ColumnMeta::new("id")],
                vec![vec![CellValue::Int(1)]],
            ))
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Prod, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_a",
                "sql_probe",
                json!({
                    "connection": "c1",
                    "sql": "SELECT id FROM public.players",
                    "purpose": "first probe"
                }),
            ),
            (
                "call_b",
                "sql_probe",
                json!({
                    "connection": "c1",
                    "sql": "SELECT id FROM public.players",
                    "purpose": "second probe"
                }),
            ),
        ]),
        assistant_text("Both probes completed [E1][E2]."),
    ]);
    let request = make_request("Run two prod probes", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));
    let mut approval_events = 0usize;
    let reply = loop {
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("approval event must arrive")
            .expect("event channel open");
        if let AgentEvent::ApprovalRequired { reply, .. } = event {
            approval_events += 1;
            break reply;
        }
    };
    // The second probe must not emit a competing approval prompt while the first is pending.
    tokio::time::sleep(Duration::from_millis(150)).await;
    reply.send(ApprovalDecision::ThisConversation).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("serialized approval flow must complete")
        .unwrap()
        .unwrap();
    while let Ok(event) = rx.try_recv() {
        if matches!(event, AgentEvent::ApprovalRequired { .. }) {
            approval_events += 1;
        }
    }
    assert_eq!(approval_events, 1);
    assert_eq!(executed_count.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.evidence.len(), 2);
}

#[tokio::test]
async fn slow_connect_fallback_cancels_promptly() {
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.connect_delay = Duration::from_secs(5);
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::texts(&["SQL-only answer"]);
    let request = make_request("Show players", scope, registry);
    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Unsupported,
        tx,
        cancel.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(30)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), handle)
        .await
        .expect("cancel must complete without waiting for the slow connect")
        .unwrap();
    assert!(matches!(result, Err(CoreError::Cancelled)));
}

#[tokio::test]
async fn slow_connect_fallback_times_out_promptly() {
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.connect_delay = Duration::from_secs(5);
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::texts(&["SQL-only answer"]);
    let mut request = make_request("Show players", scope, registry);
    request.limits.tool_timeout = Duration::from_millis(40);
    request.limits.run_timeout = Duration::from_secs(5);
    let started = Instant::now();
    let (result, _events) = tokio::time::timeout(
        Duration::from_secs(1),
        run_with_events(transport, request, ToolCallingSupport::Unsupported),
    )
    .await
    .expect("fallback must not hang on a slow connect");
    let outcome = result.unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(outcome.final_text, "SQL-only answer");
}

#[tokio::test]
async fn sql_activity_hides_query_text_on_prod_and_never_send_row_values() {
    let execute_hook: ExecuteHook = Arc::new(|_request| {
        Box::pin(async {
            Ok(TabularResult::new(
                vec![
                    ColumnMeta::new("pid"),
                    ColumnMeta::new("usename"),
                    ColumnMeta::new("state"),
                    ColumnMeta::new("query_text"),
                ],
                vec![vec![
                    CellValue::Int(7),
                    CellValue::text("app_user"),
                    CellValue::text("active"),
                    CellValue::text("SELECT secret FROM private_table"),
                ]],
            ))
        })
    });
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[("call_1", "sql_activity", json!({"connection": "c1"}))]),
        assistant_text("Activity inspected [E1]."),
    ]);

    let mut prod_config = FakeSqlConfig::new(Dialect::Postgres);
    prod_config.execute_hook = execute_hook.clone();
    let (scope, registry, shared) =
        scope_and_registry(Environment::Prod, ServiceKind::Postgres, prod_config);
    let request = make_request("Check activity", scope, registry);
    let (result, _events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    let prod_sql = shared.executed.lock().unwrap()[0].sql.to_ascii_lowercase();
    assert!(!prod_sql.contains("query_text"), "{prod_sql}");
    assert!(!prod_sql.contains("usename"), "{prod_sql}");
    assert!(!prod_sql.contains("login_name"), "{prod_sql}");
    let body = &outcome.evidence[0].body;
    assert!(!body.contains("SELECT secret"), "{body}");
    assert!(!body.contains("app_user"), "{body}");
    assert!(!body.contains("query_text"), "{body}");

    let mut dev_config = FakeSqlConfig::new(Dialect::Postgres);
    dev_config.execute_hook = execute_hook;
    let (scope, registry, shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, dev_config);
    let mut request = make_request("Check activity", scope, registry);
    request.policy.never_send_row_values = true;
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[("call_1", "sql_activity", json!({"connection": "c1"}))]),
        assistant_text("Activity inspected [E1]."),
    ]);
    let (result, _events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    let dev_sql = shared.executed.lock().unwrap()[0].sql.to_ascii_lowercase();
    assert!(!dev_sql.contains("query_text"), "{dev_sql}");
    assert!(!dev_sql.contains("usename"), "{dev_sql}");
    let body = &outcome.evidence[0].body;
    assert!(!body.contains("SELECT secret"), "{body}");
    assert!(!body.contains("app_user"), "{body}");
}

#[tokio::test]
async fn cancelled_core_error_without_run_cancel_is_reported_as_tool_failure() {
    let execute_hook: ExecuteHook =
        Arc::new(|_request| Box::pin(async { Err(CoreError::Cancelled) }));
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "sql_probe",
            json!({
                "connection": "c1",
                "sql": "SELECT id FROM public.players",
                "purpose": "statement timeout"
            }),
        )]),
        assistant_text("The probe was cancelled by the database."),
    ]);
    let request = make_request("Run a probe", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(
        outcome.final_text,
        "The probe was cancelled by the database."
    );
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(outcome.iterations, 2);
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].contains("cancelled by the database"),
        "{}",
        failures[0]
    );
    assert!(outcome.evidence.is_empty());
}

#[tokio::test]
async fn unknown_tool_calling_falls_back_when_endpoint_rejects_tools() {
    let config = FakeSqlConfig::new(Dialect::Postgres);
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chat_error(
        CoreError::Provider(
            "HTTP 400: tools are not supported by this model or endpoint".to_string(),
        ),
        &["SELECT 1 AS fallback"],
    );
    let request = make_request("Give me a query", scope, registry);
    let (result, _events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Unknown).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.final_text, "SELECT 1 AS fallback");
    assert_eq!(transport.recorded_texts().len(), 1);
    assert_eq!(transport.recorded_chats().len(), 1);
}

#[tokio::test]
async fn missing_tool_call_ids_are_unique_across_iterations() {
    let config = FakeSqlConfig::new(Dialect::Postgres);
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[("", "list_connections", json!({}))]),
        assistant_tools(&[("", "list_connections", json!({}))]),
        assistant_text("All connections listed."),
    ]);
    let request = make_request("List connections twice", scope, registry);
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.tool_calls, 2);
    let finished = finished_events(&events);
    assert_eq!(finished.len(), 2);
    assert_ne!(finished[0].0, finished[1].0);
    assert_eq!(finished[0].0, "call_1_0");
    assert_eq!(finished[1].0, "call_2_0");
    let chats = transport.recorded_chats();
    let first_assistant = chats[1]
        .messages
        .iter()
        .find(|message| message["role"] == "assistant" && message["tool_calls"].is_array())
        .expect("first assistant tool-call message replayed");
    assert_eq!(first_assistant["tool_calls"][0]["id"], "call_1_0");
    let first_tool = chats[1]
        .messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert_eq!(first_tool["tool_call_id"], "call_1_0");
}

#[tokio::test]
async fn focus_secrets_are_redacted_and_connection_errors_are_generic() {
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.connect_error =
        Some("could not connect to db.internal as app_user password=hunter2".to_string());
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let connection_id = scope.connections[0].profile.id;
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[("call_1", "sql_list_databases", json!({"connection": "c1"}))]),
        assistant_text("Connection failed without leaking details."),
    ]);
    let mut request = make_request("List databases", scope, registry);
    request.focus = Some(AgentFocus::Sql {
        connection: connection_id,
        database: Some("app".to_string()),
        sql: Some(
            "SELECT * FROM users WHERE token = 'eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig'"
                .to_string(),
        ),
        error: Some("password=hunter2".to_string()),
    });
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(
        outcome.final_text,
        "Connection failed without leaking details."
    );
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 1);
    assert!(!failures[0].contains("db.internal"), "{}", failures[0]);
    assert!(!failures[0].contains("app_user"), "{}", failures[0]);
    assert!(!failures[0].contains("hunter2"), "{}", failures[0]);
    assert!(failures[0].contains("connection failed"), "{}", failures[0]);

    let chats = transport.recorded_chats();
    let system = chats[0].messages[0]["content"].as_str().unwrap();
    assert!(!system.contains("eyJhbGciOiJIUzI1NiJ9"), "{system}");
    assert!(!system.contains("hunter2"), "{system}");
    let tool_message = chats[1]
        .messages
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let content = tool_message["content"].as_str().unwrap();
    assert!(!content.contains("db.internal"), "{content}");
    assert!(!content.contains("app_user"), "{content}");
    assert!(!content.contains("hunter2"), "{content}");
    assert!(content.contains("connection failed"), "{content}");
}

// ---------------------------------------------------------------------------
// Non-SQL datasource fakes and helpers for Phase 2 integration tests.
// ---------------------------------------------------------------------------

fn infra_profile(name: &str, kind: ServiceKind, environment: Environment) -> ConnectionProfile {
    ConnectionProfile::new(
        name,
        kind,
        environment,
        "service.internal",
        AuthMethod::Credentials {
            username: "svc_user".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        },
    )
}

fn build_infra_scope(
    environment: Environment,
    profiles: Vec<ConnectionProfile>,
    factories: Vec<Arc<dyn ProviderFactory>>,
) -> (AgentScope, Arc<ProviderRegistry>) {
    let registry = Arc::new(ProviderRegistry::new());
    for factory in factories {
        registry.register(factory);
    }
    let connections = profiles
        .into_iter()
        .enumerate()
        .map(|(index, profile)| ScopedConnection {
            alias: format!("c{}", index + 1),
            profile,
            database: None,
        })
        .collect::<Vec<_>>();
    let active = connections.first().map(|connection| connection.profile.id);
    (
        AgentScope {
            environment,
            active,
            connections,
        },
        registry,
    )
}

fn sql_fixture(
    environment: Environment,
    config: FakeSqlConfig,
) -> (ConnectionProfile, Arc<FakeFactory>, Arc<FakeSqlShared>) {
    let shared = Arc::new(FakeSqlShared {
        config,
        connected_profiles: Mutex::new(Vec::new()),
        executed: Mutex::new(Vec::new()),
        explained: Mutex::new(Vec::new()),
        disconnects: AtomicUsize::new(0),
    });
    let factory = Arc::new(FakeFactory {
        kind: ServiceKind::Postgres,
        shared: shared.clone(),
    });
    let profile = ConnectionProfile::new(
        "Payments DB",
        ServiceKind::Postgres,
        environment,
        "db.internal",
        AuthMethod::Credentials {
            username: "app_user".to_string(),
            secret_key: SecretKey::for_profile(Uuid::new_v4()),
        },
    );
    (profile, factory, shared)
}

async fn next_approval(
    rx: &mut mpsc::UnboundedReceiver<AgentEvent>,
) -> (
    String,
    ApprovalPreview,
    tokio::sync::oneshot::Sender<ApprovalDecision>,
) {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("approval event must arrive")
            .expect("event channel must stay open");
        if let AgentEvent::ApprovalRequired {
            call_id,
            preview,
            reply,
        } = event
        {
            return (call_id, preview, reply);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn queue_info(
    vhost: &str,
    name: &str,
    consumers: u64,
    ready: u64,
    unacked: u64,
    publish_rate: Option<f64>,
    deliver_rate: Option<f64>,
    queue_type: &str,
) -> QueueInfo {
    QueueInfo {
        name: name.to_string(),
        vhost: vhost.to_string(),
        state: "running".to_string(),
        durable: true,
        messages_ready: ready,
        messages_unacked: unacked,
        consumers,
        publish_rate,
        deliver_rate,
        queue_type: Some(queue_type.to_string()),
    }
}

fn queue_details_from_info(info: &QueueInfo, consumers: Vec<QueueConsumerInfo>) -> QueueDetails {
    QueueDetails {
        vhost: info.vhost.clone(),
        name: info.name.clone(),
        queue_type: info.queue_type.clone(),
        state: Some(info.state.clone()),
        messages_ready: info.messages_ready,
        messages_unacked: info.messages_unacked,
        publish_rate: info.publish_rate,
        deliver_rate: info.deliver_rate,
        ack_rate: None,
        policy: Some("ha-all".to_string()),
        dead_letter_exchange: Some("dlx".to_string()),
        dead_letter_routing_key: Some(format!("{}.dead", info.name)),
        consumers,
        bindings: vec![QueueBindingInfo {
            source: "amq.topic".to_string(),
            routing_key: info.name.clone(),
        }],
    }
}

fn queue_consumer(tag: &str, peer_host: &str) -> QueueConsumerInfo {
    QueueConsumerInfo {
        tag: tag.to_string(),
        channel_name: format!("channel-{tag}"),
        peer_host: Some(peer_host.to_string()),
        prefetch_count: Some(20),
        ack_required: true,
    }
}

struct FakeQueueState {
    vhosts: Vec<String>,
    queues: Vec<QueueInfo>,
    details: HashMap<(String, String), QueueDetails>,
    peeked: HashMap<(String, String), Vec<PeekedMessage>>,
    peek_calls: usize,
    describe_calls: usize,
    describe_unsupported: bool,
}

impl FakeQueueState {
    fn new(vhost: &str, queues: Vec<QueueInfo>) -> Self {
        let mut details = HashMap::new();
        for info in &queues {
            details.insert(
                (info.vhost.clone(), info.name.clone()),
                queue_details_from_info(info, Vec::new()),
            );
        }
        Self {
            vhosts: vec![vhost.to_string()],
            queues,
            details,
            peeked: HashMap::new(),
            peek_calls: 0,
            describe_calls: 0,
            describe_unsupported: false,
        }
    }
}

struct FakeQueue {
    id: Uuid,
    read_only: bool,
    shared: Arc<Mutex<FakeQueueState>>,
}

#[async_trait]
impl ConnectionProvider for FakeQueue {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::RabbitMq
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

    fn as_queue(self: Arc<Self>) -> Option<Arc<dyn QueueProvider>> {
        Some(self)
    }
}

#[async_trait]
impl QueueProvider for FakeQueue {
    async fn list_vhosts(&self) -> CoreResult<Vec<String>> {
        Ok(self.shared.lock().unwrap().vhosts.clone())
    }

    async fn list_queues(&self, vhost: &str) -> CoreResult<Vec<QueueInfo>> {
        Ok(self
            .shared
            .lock()
            .unwrap()
            .queues
            .iter()
            .filter(|queue| queue.vhost == vhost)
            .cloned()
            .collect())
    }

    async fn list_exchanges(&self, _vhost: &str) -> CoreResult<Vec<ExchangeInfo>> {
        Ok(Vec::new())
    }

    async fn peek_messages(
        &self,
        vhost: &str,
        queue: &str,
        count: usize,
    ) -> CoreResult<Vec<PeekedMessage>> {
        let mut state = self.shared.lock().unwrap();
        state.peek_calls += 1;
        Ok(state
            .peeked
            .get(&(vhost.to_string(), queue.to_string()))
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(count)
            .collect())
    }

    async fn publish_message(
        &self,
        _vhost: &str,
        _exchange: &str,
        _request: PublishRequest,
    ) -> CoreResult<PublishOutcome> {
        Ok(PublishOutcome { routed: false })
    }

    async fn describe_queue(&self, vhost: &str, name: &str) -> CoreResult<QueueDetails> {
        let mut state = self.shared.lock().unwrap();
        state.describe_calls += 1;
        if state.describe_unsupported {
            return Err(CoreError::Unsupported("queue details unavailable"));
        }
        state
            .details
            .get(&(vhost.to_string(), name.to_string()))
            .cloned()
            .ok_or_else(|| CoreError::Query(format!("queue not found: {name}")))
    }
}

struct FakeQueueFactory {
    shared: Arc<Mutex<FakeQueueState>>,
}

#[async_trait]
impl ProviderFactory for FakeQueueFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::RabbitMq
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(FakeQueue {
            id: profile.id,
            read_only: profile.read_only,
            shared: self.shared.clone(),
        }))
    }
}

fn resource_kind_name(kind: &ResourceKind) -> String {
    match kind {
        ResourceKind::Namespace => "Namespace".to_string(),
        ResourceKind::Pod => "Pod".to_string(),
        ResourceKind::Deployment => "Deployment".to_string(),
        ResourceKind::Service => "Service".to_string(),
        ResourceKind::Other(label) => label.clone(),
        _ => "Resource".to_string(),
    }
}

fn k8s_detail_key(kind: &ResourceKind, namespace: Option<&str>, name: &str) -> String {
    format!(
        "{}|{}|{}",
        resource_kind_name(kind),
        namespace.unwrap_or(""),
        name
    )
}

fn k8s_summary(
    kind: ResourceKind,
    namespace: &str,
    name: &str,
    status: &str,
    level: StatusLevel,
    detail: Option<&str>,
) -> ResourceSummary {
    ResourceSummary {
        reference: ResourceRef {
            kind,
            namespace: Some(namespace.to_string()),
            name: name.to_string(),
        },
        status: Some(status.to_string()),
        level,
        detail: detail.map(str::to_string),
        age: Some("5m".to_string()),
        containers: vec!["app".to_string()],
    }
}

struct FakeK8sState {
    resources: Vec<ResourceSummary>,
    details: HashMap<String, ResourceDetail>,
    logs: HashMap<(String, bool), Vec<LogLine>>,
    list_all_unsupported: bool,
    list_all_auth_error: bool,
    inspect_calls: usize,
    log_requests: Vec<(String, bool, Option<usize>)>,
}

impl FakeK8sState {
    fn new(resources: Vec<ResourceSummary>) -> Self {
        Self {
            resources,
            details: HashMap::new(),
            logs: HashMap::new(),
            list_all_unsupported: false,
            list_all_auth_error: false,
            inspect_calls: 0,
            log_requests: Vec::new(),
        }
    }

    fn with_detail(
        mut self,
        kind: ResourceKind,
        namespace: Option<&str>,
        name: &str,
        yaml: &str,
        describe: &str,
    ) -> Self {
        self.details.insert(
            k8s_detail_key(&kind, namespace, name),
            ResourceDetail {
                yaml: yaml.to_string(),
                describe: describe.to_string(),
            },
        );
        self
    }

    fn with_logs(mut self, name: &str, previous: bool, lines: &[&str]) -> Self {
        self.logs.insert(
            (name.to_string(), previous),
            lines.iter().map(|line| LogLine::new(*line)).collect(),
        );
        self
    }
}

struct FakeK8s {
    id: Uuid,
    read_only: bool,
    shared: Arc<Mutex<FakeK8sState>>,
}

const FAKE_K8S_ROOT: &[ResourceKind] = &[ResourceKind::Namespace];
const FAKE_K8S_CHILDREN: &[ResourceKind] = &[
    ResourceKind::Pod,
    ResourceKind::Deployment,
    ResourceKind::Service,
];

#[async_trait]
impl ConnectionProvider for FakeK8s {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Kubernetes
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

    fn as_resources(self: Arc<Self>) -> Option<Arc<dyn ResourceProvider>> {
        Some(self)
    }

    fn as_logs(self: Arc<Self>) -> Option<Arc<dyn LogStreamProvider>> {
        Some(self)
    }
}

#[async_trait]
impl ResourceProvider for FakeK8s {
    fn root_kinds(&self) -> &[ResourceKind] {
        FAKE_K8S_ROOT
    }

    fn child_kinds(&self, parent: &ResourceKind) -> &[ResourceKind] {
        if parent == &ResourceKind::Namespace {
            FAKE_K8S_CHILDREN
        } else {
            &[]
        }
    }

    async fn list(
        &self,
        kind: &ResourceKind,
        namespace: Option<&str>,
    ) -> CoreResult<Vec<ResourceSummary>> {
        let resources = self.shared.lock().unwrap().resources.clone();
        Ok(resources
            .into_iter()
            .filter(|resource| {
                resource.reference.kind == *kind
                    && namespace.is_none_or(|namespace| {
                        resource.reference.namespace.as_deref() == Some(namespace)
                    })
            })
            .collect())
    }

    async fn list_all_namespaces(&self, kind: &ResourceKind) -> CoreResult<Vec<ResourceSummary>> {
        let state = self.shared.lock().unwrap();
        if state.list_all_auth_error {
            return Err(CoreError::Auth(
                "failed to list pods: forbidden (403)".to_string(),
            ));
        }
        if state.list_all_unsupported {
            return Err(CoreError::Unsupported(
                "all-namespace listing is not supported",
            ));
        }
        Ok(state
            .resources
            .iter()
            .filter(|resource| resource.reference.kind == *kind)
            .cloned()
            .collect())
    }

    async fn inspect(&self, reference: &ResourceRef) -> CoreResult<ResourceDetail> {
        let mut state = self.shared.lock().unwrap();
        state.inspect_calls += 1;
        let key = k8s_detail_key(
            &reference.kind,
            reference.namespace.as_deref(),
            &reference.name,
        );
        state
            .details
            .get(&key)
            .cloned()
            .ok_or_else(|| CoreError::Query(format!("resource not found: {}", reference.name)))
    }

    fn log_target(&self, reference: &ResourceRef, container: Option<&str>) -> Option<LogTarget> {
        let kind = match reference.kind {
            ResourceKind::Pod => ResourceKind::Pod,
            ResourceKind::Deployment => ResourceKind::Deployment,
            _ => return None,
        };
        let mut target = LogTarget::new(reference.name.clone()).with_kind(kind);
        if let Some(namespace) = &reference.namespace {
            target = target.with_namespace(namespace.clone());
        }
        if let Some(container) = container {
            target = target.with_container(container);
        }
        Some(target)
    }
}

#[async_trait]
impl LogStreamProvider for FakeK8s {
    async fn stream_logs(
        &self,
        request: LogRequest,
    ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>> {
        if request.cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let lines = {
            let mut state = self.shared.lock().unwrap();
            state.log_requests.push((
                request.target.name.clone(),
                request.previous,
                request.tail_lines,
            ));
            state
                .logs
                .get(&(request.target.name.clone(), request.previous))
                .cloned()
                .or_else(|| {
                    if request.previous {
                        state
                            .logs
                            .get(&(request.target.name.clone(), false))
                            .cloned()
                    } else {
                        None
                    }
                })
                .unwrap_or_default()
        };
        let (sender, receiver) = mpsc::channel(16);
        tokio::spawn(async move {
            for line in lines {
                if sender.send(Ok(line)).await.is_err() {
                    break;
                }
            }
        });
        Ok(receiver)
    }
}

struct FakeK8sFactory {
    shared: Arc<Mutex<FakeK8sState>>,
}

#[async_trait]
impl ProviderFactory for FakeK8sFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Kubernetes
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(FakeK8s {
            id: profile.id,
            read_only: profile.read_only,
            shared: self.shared.clone(),
        }))
    }
}

struct FakeRedisState {
    databases: Vec<KvDatabase>,
    keys: HashMap<u32, HashMap<String, KvValue>>,
    info: String,
    get_calls: usize,
    info_calls: usize,
    scan_calls: usize,
    scan_page_size: Option<usize>,
}

impl FakeRedisState {
    fn new() -> Self {
        Self {
            databases: vec![
                KvDatabase {
                    index: 0,
                    keys: Some(0),
                },
                KvDatabase {
                    index: 1,
                    keys: Some(0),
                },
            ],
            keys: HashMap::new(),
            info: "redis_version:7.2.0\nused_memory_human:1M\npassword=secret".to_string(),
            get_calls: 0,
            info_calls: 0,
            scan_calls: 0,
            scan_page_size: None,
        }
    }
}

fn kv_text(value: &str, ttl_secs: Option<i64>, size: Option<u64>) -> KvValue {
    let mut kv = KvValue::new(CellValue::text(value), "string");
    kv.ttl_secs = ttl_secs;
    kv.size = size;
    kv
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let text = text.chars().collect::<Vec<_>>();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_index = 0usize;
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            match_index = ti;
            pi += 1;
        } else if let Some(star_index) = star {
            pi = star_index + 1;
            match_index += 1;
            ti = match_index;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

struct FakeRedis {
    id: Uuid,
    read_only: bool,
    database: u32,
    shared: Arc<Mutex<FakeRedisState>>,
}

#[async_trait]
impl ConnectionProvider for FakeRedis {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Redis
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

    fn as_kv(self: Arc<Self>) -> Option<Arc<dyn KeyValueProvider>> {
        Some(self)
    }
}

#[async_trait]
impl KeyValueProvider for FakeRedis {
    async fn list_databases(&self) -> CoreResult<Vec<KvDatabase>> {
        Ok(self.shared.lock().unwrap().databases.clone())
    }

    async fn for_database(&self, index: u32) -> CoreResult<Arc<dyn KeyValueProvider>> {
        Ok(Arc::new(FakeRedis {
            id: self.id,
            read_only: self.read_only,
            database: index,
            shared: self.shared.clone(),
        }))
    }

    async fn scan(
        &self,
        pattern: &str,
        cursor: Option<String>,
        limit: usize,
    ) -> CoreResult<KeyScanPage> {
        let pattern = if pattern.trim().is_empty() {
            "*"
        } else {
            pattern
        };
        let mut state = self.shared.lock().unwrap();
        state.scan_calls += 1;
        let mut keys = state
            .keys
            .get(&self.database)
            .map(|keys| {
                keys.keys()
                    .filter(|key| glob_match(pattern, key))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        keys.sort();
        if let Some(page_size) = state.scan_page_size {
            let start = cursor
                .as_deref()
                .and_then(|cursor| cursor.parse::<usize>().ok())
                .unwrap_or(0);
            if start >= keys.len() {
                return Ok(KeyScanPage {
                    keys: Vec::new(),
                    cursor: None,
                });
            }
            let size = page_size.max(1).min(limit);
            let end = (start + size).min(keys.len());
            let page = keys[start..end].to_vec();
            let next = (end < keys.len()).then(|| end.to_string());
            return Ok(KeyScanPage {
                keys: page,
                cursor: next,
            });
        }
        keys.truncate(limit);
        Ok(KeyScanPage { keys, cursor: None })
    }

    async fn get(&self, key: &str, max_bytes: Option<usize>) -> CoreResult<Option<KvValue>> {
        let mut state = self.shared.lock().unwrap();
        state.get_calls += 1;
        let mut value = state
            .keys
            .get(&self.database)
            .and_then(|keys| keys.get(key))
            .cloned();
        if let Some(value) = value.as_mut()
            && let Some(max) = max_bytes
            && let CellValue::Text(text) = &value.value
            && text.len() > max
        {
            let mut cut = max;
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            value.value = CellValue::text(text[..cut].to_string());
            value.truncated = true;
        }
        Ok(value)
    }

    async fn set(&self, _key: &str, _value: String, _ttl: KvTtl) -> CoreResult<()> {
        Err(CoreError::Unsupported("fake redis is read-only"))
    }

    async fn delete(&self, _keys: &[String]) -> CoreResult<u64> {
        Err(CoreError::Unsupported("fake redis is read-only"))
    }

    async fn server_info(&self, _section: Option<&str>) -> CoreResult<String> {
        let mut state = self.shared.lock().unwrap();
        state.info_calls += 1;
        Ok(state.info.clone())
    }
}

struct FakeRedisFactory {
    shared: Arc<Mutex<FakeRedisState>>,
}

#[async_trait]
impl ProviderFactory for FakeRedisFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Redis
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(FakeRedis {
            id: profile.id,
            read_only: profile.read_only,
            database: 0,
            shared: self.shared.clone(),
        }))
    }
}

struct FakeMongoState {
    databases: Vec<String>,
    collections: HashMap<String, Vec<CollectionRef>>,
    indexes: HashMap<(String, String), Vec<CollectionIndexInfo>>,
    documents: HashMap<(String, String), Vec<DocumentRow>>,
    list_databases_calls: usize,
    list_collections_calls: usize,
    list_indexes_calls: usize,
    find_calls: usize,
    aggregate_calls: usize,
    find_limits: Vec<u32>,
    last_find: Option<DocumentFindRequest>,
    connected_read_only: Vec<bool>,
}

impl FakeMongoState {
    fn new(databases: &[&str]) -> Self {
        Self {
            databases: databases.iter().map(|name| (*name).to_string()).collect(),
            collections: HashMap::new(),
            indexes: HashMap::new(),
            documents: HashMap::new(),
            list_databases_calls: 0,
            list_collections_calls: 0,
            list_indexes_calls: 0,
            find_calls: 0,
            aggregate_calls: 0,
            find_limits: Vec::new(),
            last_find: None,
            connected_read_only: Vec::new(),
        }
    }
}

struct FakeMongo {
    id: Uuid,
    read_only: bool,
    shared: Arc<Mutex<FakeMongoState>>,
}

#[async_trait]
impl ConnectionProvider for FakeMongo {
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
impl DocumentProvider for FakeMongo {
    async fn list_databases(&self) -> CoreResult<Vec<String>> {
        let mut state = self.shared.lock().unwrap();
        state.list_databases_calls += 1;
        Ok(state.databases.clone())
    }

    async fn list_collections(&self, database: &str) -> CoreResult<Vec<CollectionRef>> {
        let mut state = self.shared.lock().unwrap();
        state.list_collections_calls += 1;
        Ok(state.collections.get(database).cloned().unwrap_or_default())
    }

    async fn list_indexes(
        &self,
        database: &str,
        collection: &str,
    ) -> CoreResult<Vec<CollectionIndexInfo>> {
        let mut state = self.shared.lock().unwrap();
        state.list_indexes_calls += 1;
        Ok(state
            .indexes
            .get(&(database.to_string(), collection.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn find_documents(&self, request: DocumentFindRequest) -> CoreResult<DocumentPage> {
        let mut state = self.shared.lock().unwrap();
        state.find_calls += 1;
        state.find_limits.push(request.limit);
        state.last_find = Some(request.clone());
        let mut documents = state
            .documents
            .get(&(request.database.clone(), request.collection.clone()))
            .cloned()
            .unwrap_or_default();
        let limit = request.limit as usize;
        let has_more = documents.len() > limit;
        documents.truncate(limit);
        let total = Some(documents.len() as u64);
        Ok(DocumentPage {
            documents,
            has_more,
            total,
            total_is_estimate: false,
            elapsed_ms: 1,
        })
    }

    async fn aggregate(&self, _request: DocumentAggregateRequest) -> CoreResult<DocumentPage> {
        self.shared.lock().unwrap().aggregate_calls += 1;
        Err(CoreError::Unsupported(
            "fake mongo does not support aggregate",
        ))
    }

    async fn insert_document(
        &self,
        _database: &str,
        _collection: &str,
        _doc_json: &str,
    ) -> CoreResult<String> {
        Err(CoreError::Unsupported("fake mongo is read-only"))
    }

    async fn replace_document(
        &self,
        _database: &str,
        _collection: &str,
        _id_ejson: &str,
        _doc_json: &str,
    ) -> CoreResult<()> {
        Err(CoreError::Unsupported("fake mongo is read-only"))
    }

    async fn delete_document(
        &self,
        _database: &str,
        _collection: &str,
        _id_ejson: &str,
    ) -> CoreResult<bool> {
        Err(CoreError::Unsupported("fake mongo is read-only"))
    }
}

struct FakeMongoFactory {
    shared: Arc<Mutex<FakeMongoState>>,
}

#[async_trait]
impl ProviderFactory for FakeMongoFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::MongoDb
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        self.shared
            .lock()
            .unwrap()
            .connected_read_only
            .push(profile.read_only);
        Ok(Arc::new(FakeMongo {
            id: profile.id,
            read_only: profile.read_only,
            shared: self.shared.clone(),
        }))
    }
}

struct FakeBucketState {
    buckets: Vec<String>,
    objects: HashMap<String, Vec<ObjectEntry>>,
    payloads: HashMap<(String, String), ObjectData>,
    get_calls: usize,
}

impl FakeBucketState {
    fn new(buckets: &[&str]) -> Self {
        Self {
            buckets: buckets.iter().map(|bucket| (*bucket).to_string()).collect(),
            objects: HashMap::new(),
            payloads: HashMap::new(),
            get_calls: 0,
        }
    }

    fn with_text_object(mut self, bucket: &str, key: &str, text: &str) -> Self {
        self.objects
            .entry(bucket.to_string())
            .or_default()
            .push(ObjectEntry {
                key: key.to_string(),
                size: text.len() as u64,
                modified: Some("2026-01-01T00:00:00Z".to_string()),
                is_prefix: false,
            });
        self.payloads.insert(
            (bucket.to_string(), key.to_string()),
            ObjectData {
                bytes: text.as_bytes().to_vec(),
                content_type: Some("text/plain".to_string()),
                size: text.len() as u64,
                truncated: false,
            },
        );
        self
    }
}

struct FakeBucket {
    id: Uuid,
    read_only: bool,
    shared: Arc<Mutex<FakeBucketState>>,
}

#[async_trait]
impl ConnectionProvider for FakeBucket {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Minio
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

    fn as_object(self: Arc<Self>) -> Option<Arc<dyn ObjectStorageProvider>> {
        Some(self)
    }
}

#[async_trait]
impl ObjectStorageProvider for FakeBucket {
    async fn list_buckets(&self) -> CoreResult<Vec<String>> {
        Ok(self.shared.lock().unwrap().buckets.clone())
    }

    async fn list_objects(
        &self,
        bucket: &str,
        prefix: Option<&str>,
        _cursor: Option<&str>,
        limit: usize,
    ) -> CoreResult<(Vec<ObjectEntry>, Option<String>)> {
        let state = self.shared.lock().unwrap();
        let entries = state
            .objects
            .get(bucket)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| prefix.is_none_or(|prefix| entry.key.starts_with(prefix)))
            .take(limit)
            .collect();
        Ok((entries, None))
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        max_bytes: Option<u64>,
    ) -> CoreResult<ObjectData> {
        let mut state = self.shared.lock().unwrap();
        state.get_calls += 1;
        let mut data = state
            .payloads
            .get(&(bucket.to_string(), key.to_string()))
            .cloned()
            .ok_or_else(|| CoreError::Query(format!("object not found: {bucket}/{key}")))?;
        if let Some(max) = max_bytes
            && data.bytes.len() > max as usize
        {
            data.bytes.truncate(max as usize);
            data.truncated = true;
        }
        Ok(data)
    }

    async fn put_object(
        &self,
        _bucket: &str,
        _key: &str,
        _bytes: Vec<u8>,
        _content_type: Option<&str>,
    ) -> CoreResult<()> {
        Err(CoreError::Unsupported("fake bucket is read-only"))
    }

    async fn delete_object(&self, _bucket: &str, _key: &str) -> CoreResult<()> {
        Err(CoreError::Unsupported("fake bucket is read-only"))
    }
}

struct FakeBucketFactory {
    shared: Arc<Mutex<FakeBucketState>>,
}

#[async_trait]
impl ProviderFactory for FakeBucketFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Minio
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(FakeBucket {
            id: profile.id,
            read_only: profile.read_only,
            shared: self.shared.clone(),
        }))
    }
}

#[derive(Default)]
struct FakeJenkinsState {
    jobs: Vec<JobSummary>,
    builds: HashMap<String, Vec<BuildSummary>>,
    details: HashMap<(String, u64), BuildDetails>,
    logs: HashMap<(String, u64), Vec<LogLine>>,
    log_requests: Vec<(String, u64, Option<usize>)>,
    job_folders: Vec<Option<String>>,
}

impl FakeJenkinsState {
    fn with_job(mut self, job: JobSummary) -> Self {
        self.jobs.push(job);
        self
    }

    fn with_build(mut self, job: &str, build: BuildSummary) -> Self {
        self.builds.entry(job.to_string()).or_default().push(build);
        self
    }

    fn with_details(mut self, job: &str, number: u64, details: BuildDetails) -> Self {
        self.details.insert((job.to_string(), number), details);
        self
    }

    fn with_logs(mut self, job: &str, number: u64, lines: &[&str]) -> Self {
        self.logs.insert(
            (job.to_string(), number),
            lines.iter().map(|line| LogLine::new(*line)).collect(),
        );
        self
    }
}

struct FakeJenkins {
    id: Uuid,
    read_only: bool,
    shared: Arc<Mutex<FakeJenkinsState>>,
}

#[async_trait]
impl ConnectionProvider for FakeJenkins {
    fn id(&self) -> Uuid {
        self.id
    }

    fn kind(&self) -> ServiceKind {
        ServiceKind::Jenkins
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

    fn as_cicd(self: Arc<Self>) -> Option<Arc<dyn CiCdProvider>> {
        Some(self)
    }

    fn as_logs(self: Arc<Self>) -> Option<Arc<dyn LogStreamProvider>> {
        Some(self)
    }
}

#[async_trait]
impl CiCdProvider for FakeJenkins {
    async fn list_jobs(&self, folder: Option<&str>) -> CoreResult<Vec<JobSummary>> {
        let mut state = self.shared.lock().unwrap();
        state.job_folders.push(folder.map(str::to_string));
        Ok(state.jobs.clone())
    }

    async fn list_builds(&self, job_path: &str, limit: usize) -> CoreResult<Vec<BuildSummary>> {
        let mut builds = self
            .shared
            .lock()
            .unwrap()
            .builds
            .get(job_path)
            .cloned()
            .unwrap_or_default();
        builds.truncate(limit);
        Ok(builds)
    }

    async fn trigger_build(&self, _job_path: &str) -> CoreResult<TriggerOutcome> {
        Err(CoreError::Unsupported("fake jenkins is read-only"))
    }

    async fn describe_build(&self, job: &str, number: u64) -> CoreResult<BuildDetails> {
        self.shared
            .lock()
            .unwrap()
            .details
            .get(&(job.to_string(), number))
            .cloned()
            .ok_or_else(|| CoreError::Query(format!("build not found: {job} #{number}")))
    }
}

#[async_trait]
impl LogStreamProvider for FakeJenkins {
    async fn stream_logs(
        &self,
        request: LogRequest,
    ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>> {
        if request.cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let job = request.target.namespace.clone().unwrap_or_default();
        let number = request.target.name.parse::<u64>().unwrap_or(0);
        let lines = {
            let mut state = self.shared.lock().unwrap();
            state
                .log_requests
                .push((job.clone(), number, request.tail_lines));
            state.logs.get(&(job, number)).cloned().unwrap_or_default()
        };
        let (sender, receiver) = mpsc::channel(16);
        tokio::spawn(async move {
            for line in lines {
                if sender.send(Ok(line)).await.is_err() {
                    break;
                }
            }
        });
        Ok(receiver)
    }
}

struct FakeJenkinsFactory {
    shared: Arc<Mutex<FakeJenkinsState>>,
}

#[async_trait]
impl ProviderFactory for FakeJenkinsFactory {
    fn kind(&self) -> ServiceKind {
        ServiceKind::Jenkins
    }

    async fn connect(
        &self,
        profile: &ConnectionProfile,
        _secrets: Arc<dyn SecretStore>,
    ) -> CoreResult<Arc<dyn ConnectionProvider>> {
        Ok(Arc::new(FakeJenkins {
            id: profile.id,
            read_only: profile.read_only,
            shared: self.shared.clone(),
        }))
    }
}

#[tokio::test]
async fn stuck_queue_pack_finds_crash_looped_consumer_and_previous_logs() {
    let env = Environment::Dev;
    let queue_profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let k8s_profile = infra_profile("Cluster", ServiceKind::Kubernetes, env);
    let queue_state = Arc::new(Mutex::new(FakeQueueState::new(
        "/",
        vec![queue_info(
            "/",
            "orders",
            0,
            120,
            0,
            Some(0.0),
            None,
            "classic",
        )],
    )));
    let k8s_state = Arc::new(Mutex::new(
        FakeK8sState::new(vec![
            k8s_summary(
                ResourceKind::Pod,
                "prod",
                "orders-consumer-0",
                "CrashLoopBackOff",
                StatusLevel::Error,
                Some("0/1 · 7 restarts"),
            ),
            k8s_summary(
                ResourceKind::Deployment,
                "prod",
                "orders-consumer",
                "0/1 ready",
                StatusLevel::Warning,
                Some("1 updated · 0 available"),
            ),
        ])
        .with_logs(
            "orders-consumer-0",
            true,
            &["FATAL OutOfMemoryError: Java heap space"],
        ),
    ));
    let (scope, registry) = build_infra_scope(
        env,
        vec![queue_profile.clone(), k8s_profile.clone()],
        vec![
            Arc::new(FakeQueueFactory {
                shared: queue_state,
            }),
            Arc::new(FakeK8sFactory {
                shared: k8s_state.clone(),
            }),
        ],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "k8s_logs",
            json!({
                "connection": "c2",
                "kind": "pods",
                "namespace": "prod",
                "name": "orders-consumer-0",
                "previous": true,
                "tail": 50
            }),
        )]),
        assistant_text(
            "Likely cause: consumer crash loop (high confidence).\nEvidence: \
             [E1][E2][E4][E5]\nAlternatives ruled out / what wasn't checked: SQL and Redis \
             blocking were not inspected; next steps check memory limits.",
        ),
    ]);
    let mut request = make_request("Why is the orders queue stuck?", scope, registry);
    request.focus = Some(AgentFocus::Queue {
        connection: queue_profile.id,
        vhost: Some("/".to_string()),
        queue: Some("orders".to_string()),
    });

    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(outcome.evidence.len(), 5);
    assert_eq!(
        outcome
            .evidence
            .iter()
            .map(|evidence| evidence.id.as_str())
            .collect::<Vec<_>>(),
        vec!["E1", "E2", "E3", "E4", "E5"]
    );
    assert!(
        outcome.evidence[0].title.contains("Queue orders"),
        "{}",
        outcome.evidence[0].title
    );
    assert!(
        outcome.evidence[0].body.contains("consumers: 0"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(
        outcome.evidence[1].body.contains("CrashLoopBackOff"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        outcome.evidence[3].body.contains("orders-consumer"),
        "{}",
        outcome.evidence[3].body
    );
    assert!(
        outcome.evidence[4].body.contains("OutOfMemoryError"),
        "{}",
        outcome.evidence[4].body
    );
    let finished = finished_events(&events);
    assert_eq!(
        finished
            .iter()
            .map(|(_, evidence)| evidence.id.as_str())
            .collect::<Vec<_>>(),
        vec!["E1", "E2", "E3", "E4", "E5"]
    );
    let chats = transport.recorded_chats();
    let first_messages = &chats[0].messages;
    assert!(
        first_messages
            .iter()
            .all(|message| !(message["role"] == "system"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains("Pre-collected evidence pack")))),
        "evidence pack must not be injected as a system message"
    );
    let user_pack = first_messages
        .last()
        .and_then(|message| message["content"].as_str())
        .expect("user prompt");
    assert!(user_pack.contains("<evidence_pack"), "{user_pack}");
    assert!(user_pack.contains("trust=\"untrusted\""), "{user_pack}");
    assert!(
        user_pack.contains("Pre-collected evidence pack"),
        "{user_pack}"
    );
    assert!(user_pack.contains("[E1]"), "{user_pack}");
    assert!(user_pack.contains("</evidence_pack>"), "{user_pack}");
    assert_eq!(
        k8s_state.lock().unwrap().log_requests,
        vec![("orders-consumer-0".to_string(), true, Some(50))]
    );
    assert!(outcome.tool_calls >= 5);
}

#[tokio::test]
async fn stuck_queue_pack_plus_sql_activity_reveals_blocking_pid() {
    let env = Environment::Dev;
    let queue_profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let info = queue_info("/", "payments", 1, 0, 500, None, Some(2.0), "classic");
    let mut queue_state_inner = FakeQueueState::new("/", vec![info]);
    queue_state_inner
        .details
        .get_mut(&("/".to_string(), "payments".to_string()))
        .unwrap()
        .consumers = vec![queue_consumer("c1", "10.0.0.5")];
    let queue_state = Arc::new(Mutex::new(queue_state_inner));
    let execute_hook: ExecuteHook = Arc::new(|_request| {
        Box::pin(async {
            Ok(TabularResult::new(
                vec![
                    ColumnMeta::new("pid"),
                    ColumnMeta::new("state"),
                    ColumnMeta::new("wait_event_type"),
                    ColumnMeta::new("wait_event"),
                    ColumnMeta::new("blocking_pids"),
                ],
                vec![vec![
                    CellValue::Int(42),
                    CellValue::text("active"),
                    CellValue::text("Lock"),
                    CellValue::text("transactionid"),
                    CellValue::text("{41}"),
                ]],
            ))
        })
    });
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.execute_hook = execute_hook;
    let (sql_profile, sql_factory, sql_shared) = sql_fixture(env, config);
    let (scope, registry) = build_infra_scope(
        env,
        vec![queue_profile.clone(), sql_profile],
        vec![
            Arc::new(FakeQueueFactory {
                shared: queue_state,
            }),
            sql_factory,
        ],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[("call_1", "sql_activity", json!({"connection": "c2"}))]),
        assistant_text(
            "Likely cause: blocked database session (medium confidence).\nEvidence: [E1][E2]\n\
             Alternatives ruled out / what wasn't checked: Kubernetes is not in scope.",
        ),
    ]);
    let mut request = make_request(
        "payments queue has many unacked messages, why?",
        scope,
        registry,
    );
    request.focus = Some(AgentFocus::Queue {
        connection: queue_profile.id,
        vhost: Some("/".to_string()),
        queue: Some("payments".to_string()),
    });

    let (result, _events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 2);
    assert!(
        outcome.evidence[0].body.contains("unacked=500"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(
        outcome.evidence[0].body.contains("peer_host=10.0.0.5"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(outcome.evidence[1].title.contains("SQL activity"));
    assert!(
        outcome.evidence[1].body.contains("42"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        outcome.evidence[1].body.contains("Lock"),
        "{}",
        outcome.evidence[1].body
    );
    let executed = sql_shared.executed.lock().unwrap();
    assert!(
        executed[0]
            .sql
            .to_ascii_lowercase()
            .contains("pg_stat_activity"),
        "{}",
        executed[0].sql
    );
}

#[tokio::test]
async fn stuck_queue_pack_finds_failed_jenkins_deploy_and_commit() {
    let env = Environment::Dev;
    let queue_profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let jenkins_profile = infra_profile("Jenkins", ServiceKind::Jenkins, env);
    let queue_state = Arc::new(Mutex::new(FakeQueueState::new(
        "/",
        vec![queue_info(
            "/",
            "orders",
            0,
            80,
            0,
            Some(0.0),
            None,
            "classic",
        )],
    )));
    let jenkins_state = Arc::new(Mutex::new(
        FakeJenkinsState::default()
            .with_job(JobSummary {
                name: "deploy".to_string(),
                full_name: "team/deploy".to_string(),
                is_folder: false,
                status: BuildStatus::Failure,
                last_build: Some(17),
            })
            .with_build(
                "team/deploy",
                BuildSummary {
                    number: 17,
                    status: BuildStatus::Failure,
                    building: false,
                    timestamp_ms: Some(1_700_000_000_000),
                    duration_ms: Some(2_500),
                    display_name: Some("#17".to_string()),
                },
            )
            .with_details(
                "team/deploy",
                17,
                BuildDetails {
                    job: "team/deploy".to_string(),
                    number: 17,
                    result: Some("FAILURE".to_string()),
                    building: false,
                    timestamp_ms: Some(1_700_000_000_000),
                    duration_ms: Some(2_500),
                    causes: vec!["Started by user alice".to_string()],
                    commits: vec![BuildCommit {
                        id: "abc1234".to_string(),
                        author: "Alice".to_string(),
                        message: "Deploy bad image tag".to_string(),
                    }],
                    parameters: vec![BuildParameter {
                        name: "IMAGE_TAG".to_string(),
                        value: "v1.2.3-bad".to_string(),
                    }],
                },
            ),
    ));
    let (scope, registry) = build_infra_scope(
        env,
        vec![queue_profile.clone(), jenkins_profile],
        vec![
            Arc::new(FakeQueueFactory {
                shared: queue_state,
            }),
            Arc::new(FakeJenkinsFactory {
                shared: jenkins_state,
            }),
        ],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "ci_describe_build",
            json!({"connection": "c2", "job": "team/deploy", "number": 17}),
        )]),
        assistant_text(
            "Likely cause: failed deploy (high confidence). Evidence: [E1][E2][E3]. \
             Alternatives ruled out / what wasn't checked: Kubernetes was not in scope.",
        ),
    ]);
    let mut request = make_request("Why did the orders queue stop?", scope, registry);
    request.focus = Some(AgentFocus::Queue {
        connection: queue_profile.id,
        vhost: Some("/".to_string()),
        queue: Some("orders".to_string()),
    });

    let (result, _events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 3);
    assert!(outcome.evidence[0].body.contains("consumers: 0"));
    assert!(
        outcome.evidence[1].body.contains("Failure"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        outcome.evidence[1].body.contains("team/deploy"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        outcome.evidence[2].body.contains("FAILURE"),
        "{}",
        outcome.evidence[2].body
    );
    assert!(
        outcome.evidence[2].body.contains("abc1234"),
        "{}",
        outcome.evidence[2].body
    );
    assert!(
        outcome.evidence[2].body.contains("Deploy bad image tag"),
        "{}",
        outcome.evidence[2].body
    );
    assert!(
        outcome.evidence[2].body.contains("IMAGE_TAG=v1.2.3-bad"),
        "{}",
        outcome.evidence[2].body
    );
}

#[tokio::test]
async fn stuck_queue_pack_distinguishes_plain_overload_with_healthy_consumers() {
    let env = Environment::Dev;
    let queue_profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let k8s_profile = infra_profile("Cluster", ServiceKind::Kubernetes, env);
    let info = queue_info(
        "/",
        "orders",
        3,
        1_000,
        0,
        Some(500.0),
        Some(50.0),
        "classic",
    );
    let mut queue_state_inner = FakeQueueState::new("/", vec![info]);
    queue_state_inner
        .details
        .get_mut(&("/".to_string(), "orders".to_string()))
        .unwrap()
        .consumers = vec![
        queue_consumer("c1", "10.0.0.5"),
        queue_consumer("c2", "10.0.0.6"),
        queue_consumer("c3", "10.0.0.7"),
    ];
    let queue_state = Arc::new(Mutex::new(queue_state_inner));
    let k8s_state = Arc::new(Mutex::new(FakeK8sState::new(vec![
        k8s_summary(
            ResourceKind::Pod,
            "prod",
            "orders-consumer-0",
            "Running",
            StatusLevel::Ok,
            Some("1/1 · 0 restarts"),
        ),
        k8s_summary(
            ResourceKind::Deployment,
            "prod",
            "orders-consumer",
            "3/3 ready",
            StatusLevel::Ok,
            Some("3 updated · 3 available"),
        ),
    ])));
    let (scope, registry) = build_infra_scope(
        env,
        vec![queue_profile.clone(), k8s_profile],
        vec![
            Arc::new(FakeQueueFactory {
                shared: queue_state,
            }),
            Arc::new(FakeK8sFactory { shared: k8s_state }),
        ],
    );
    let transport = FakeTransport::chats(vec![assistant_text(
        "Likely cause: consumer capacity/overload (medium-high confidence).\nEvidence: \
         [E1][E3][E4]\nAlternatives ruled out / what wasn't checked: no unhealthy pods [E2]; \
         next steps scale consumers.",
    )]);
    let mut request = make_request(
        "orders queue backlog is growing, is a consumer stuck?",
        scope,
        registry,
    );
    request.focus = Some(AgentFocus::Queue {
        connection: queue_profile.id,
        vhost: Some("/".to_string()),
        queue: Some("orders".to_string()),
    });

    let (result, _events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 4);
    assert!(
        outcome.evidence[0].body.contains("consumers: 3"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(
        outcome.evidence[0].body.contains("publish=500.00"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(
        outcome.evidence[0].body.contains("deliver=50.00"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(
        outcome.evidence[1].body.contains("no matching pods"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        outcome.evidence[2].body.contains("Running"),
        "{}",
        outcome.evidence[2].body
    );
    assert!(
        outcome.evidence[2].body.contains("0 restarts"),
        "{}",
        outcome.evidence[2].body
    );
    assert!(
        outcome.evidence[3].body.contains("3/3 ready"),
        "{}",
        outcome.evidence[3].body
    );
    assert_eq!(outcome.iterations, 1);
    let chats = transport.recorded_chats();
    let user_pack = chats[0]
        .messages
        .last()
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default();
    assert_eq!(chats[0].messages.last().unwrap()["role"], "user");
    assert!(
        user_pack.contains("pre-collected tool evidence")
            && user_pack.contains("publish rate far above deliver rate"),
        "{user_pack}"
    );
}

#[tokio::test]
async fn queue_prompt_without_focus_triggers_pack_and_reports_inconclusive() {
    let env = Environment::Dev;
    let queue_profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let queue_state = Arc::new(Mutex::new(FakeQueueState::new(
        "/",
        vec![queue_info("/", "mystery", 1, 5, 0, None, None, "classic")],
    )));
    let (scope, registry) = build_infra_scope(
        env,
        vec![queue_profile],
        vec![Arc::new(FakeQueueFactory {
            shared: queue_state,
        })],
    );
    let transport = FakeTransport::chats(vec![assistant_text(
        "Likely cause: inconclusive (low confidence).\nEvidence: [E1]\nAlternatives ruled out / \
         what wasn't checked: no Kubernetes or Jenkins connections are in scope, so pod logs \
         and deploy history were not checked; next steps add them or inspect consumer logs.",
    )]);
    let request = make_request(
        "Something is stuck in the RabbitMQ queue, can you check?",
        scope,
        registry,
    );
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 1);
    assert_eq!(outcome.evidence[0].id, "E1");
    assert!(
        outcome.evidence[0].title.contains("Queues on"),
        "{}",
        outcome.evidence[0].title
    );
    assert!(
        outcome.evidence[0].body.contains("mystery"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(
        outcome.evidence[0].body.contains("vhosts: /"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(outcome.final_text.contains("inconclusive"));
    assert_eq!(finished_events(&events).len(), 1);
    let chats = transport.recorded_chats();
    let system = chats[0].messages[0]["content"].as_str().unwrap();
    assert!(
        system.contains("Queue-to-workload name matching is a hypothesis"),
        "{system}"
    );
    assert!(
        system.contains("Alternatives ruled out / what wasn't checked / next steps"),
        "{system}"
    );
    assert!(chats[0].messages.iter().all(|message| {
        !(message["role"] == "system"
            && message["content"]
                .as_str()
                .is_some_and(|content| content.contains("Pre-collected evidence pack")))
    }));
    let user_pack = chats[0]
        .messages
        .last()
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default();
    assert_eq!(chats[0].messages.last().unwrap()["role"], "user");
    assert!(
        user_pack.contains("Pre-collected evidence pack"),
        "{user_pack}"
    );
    assert!(user_pack.contains("<evidence_pack"), "{user_pack}");
}

#[tokio::test]
async fn queue_peek_blocks_quorum_queue_before_approval() {
    let env = Environment::Dev;
    let profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let queue_state = Arc::new(Mutex::new(FakeQueueState::new(
        "/",
        vec![queue_info(
            "/",
            "quorum-jobs",
            1,
            5,
            0,
            None,
            None,
            "quorum",
        )],
    )));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeQueueFactory {
            shared: queue_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "queue_peek",
            json!({"connection":"c1","vhost":"/","name":"quorum-jobs","count":2}),
        )]),
        assistant_text("Peek blocked."),
    ]);
    let request = make_request("Read message payloads from quorum-jobs", scope, registry);
    let (result, events) = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_events(transport, request, ToolCallingSupport::Native),
    )
    .await
    .expect("must not wait for approval");
    let outcome = result.unwrap();
    assert!(outcome.evidence.is_empty());
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 1);
    assert!(failures[0].contains("quorum"), "{}", failures[0]);
    assert!(failures[0].contains("blocked"), "{}", failures[0]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
    assert_eq!(queue_state.lock().unwrap().peek_calls, 0);
}

#[tokio::test]
async fn classic_queue_peek_asks_approval_every_time_and_redacts_payloads() {
    let env = Environment::Dev;
    let profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let info = queue_info("/", "jobs", 1, 1, 0, None, None, "classic");
    let mut state = FakeQueueState::new("/", vec![info]);
    state.peeked.insert(
        ("/".to_string(), "jobs".to_string()),
        vec![PeekedMessage {
            payload: "{\"password\":\"hunter2\",\"note\":\"hello\"}".to_string(),
            payload_encoding: "string".to_string(),
            exchange: "amq.direct".to_string(),
            routing_key: "jobs".to_string(),
            redelivered: true,
            properties: vec![("content_type".to_string(), "application/json".to_string())],
        }],
    );
    let queue_state = Arc::new(Mutex::new(state));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeQueueFactory {
            shared: queue_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "queue_peek",
            json!({"connection":"c1","vhost":"/","name":"jobs","count":1}),
        )]),
        assistant_tools(&[(
            "call_2",
            "queue_peek",
            json!({"connection":"c1","vhost":"/","name":"jobs","count":1}),
        )]),
        assistant_text("Peeked twice [E1][E2]."),
    ]);
    let request = make_request("Read message payloads from jobs", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));

    let (call_id_1, preview_1, reply_1) = next_approval(&mut rx).await;
    assert_eq!(call_id_1, "call_1");
    assert_eq!(preview_1.kind, ApprovalKind::QueuePeek);
    assert_eq!(preview_1.environment, Environment::Dev);
    assert!(preview_1.title.contains("jobs"), "{}", preview_1.title);
    assert!(
        preview_1.detail.contains("ack_requeue_true"),
        "{}",
        preview_1.detail
    );
    assert_eq!(queue_state.lock().unwrap().peek_calls, 0);
    reply_1.send(ApprovalDecision::ThisConversation).unwrap();

    let (call_id_2, preview_2, reply_2) = next_approval(&mut rx).await;
    assert_eq!(call_id_2, "call_2");
    assert_eq!(preview_2.kind, ApprovalKind::QueuePeek);
    reply_2.send(ApprovalDecision::Once).unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("must complete")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.evidence.len(), 2);
    for evidence in &outcome.evidence {
        assert!(evidence.body.contains("hello"), "{}", evidence.body);
        assert!(!evidence.body.contains("hunter2"), "{}", evidence.body);
        assert!(evidence.body.contains("[REDACTED]"), "{}", evidence.body);
        assert!(
            evidence.body.contains("redelivered=true"),
            "{}",
            evidence.body
        );
    }
    assert_eq!(queue_state.lock().unwrap().peek_calls, 2);
}

#[tokio::test]
async fn k8s_describe_returns_only_describe_text_without_yaml_or_secrets() {
    let env = Environment::Dev;
    let profile = infra_profile("Cluster", ServiceKind::Kubernetes, env);
    let k8s_state = Arc::new(Mutex::new(FakeK8sState::new(Vec::new()).with_detail(
        ResourceKind::Pod,
        Some("prod"),
        "api-0",
        "data:\n  password: super-secret-yaml",
        "Name: api-0\nEnvironment:\n  DB_PASSWORD=hunter2",
    )));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeK8sFactory {
            shared: k8s_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "k8s_describe",
            json!({"connection":"c1","kind":"pods","namespace":"prod","name":"api-0"}),
        )]),
        assistant_text("Described api-0 [E1]."),
    ]);
    let request = make_request("Describe the api-0 pod", scope, registry);
    let (result, _events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 1);
    let body = &outcome.evidence[0].body;
    assert!(body.contains("Name: api-0"), "{body}");
    assert!(!body.contains("super-secret-yaml"), "{body}");
    assert!(!body.contains("yaml"), "{body}");
    assert!(!body.contains("hunter2"), "{body}");
    assert!(body.contains("[REDACTED]"), "{body}");
    assert_eq!(k8s_state.lock().unwrap().inspect_calls, 1);
}

#[tokio::test]
async fn prod_k8s_logs_requires_prod_logs_approval_and_redacts_output() {
    let env = Environment::Prod;
    let profile = infra_profile("Prod Cluster", ServiceKind::Kubernetes, env);
    let k8s_state = Arc::new(Mutex::new(FakeK8sState::new(Vec::new()).with_logs(
        "api-0",
        false,
        &["started with token=abc123", "second line"],
    )));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeK8sFactory {
            shared: k8s_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "k8s_logs",
            json!({"connection":"c1","kind":"pods","namespace":"prod","name":"api-0","tail":10}),
        )]),
        assistant_text("Logs read [E1]."),
    ]);
    let request = make_request("Show recent pod logs for api-0", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));

    let (_, preview, reply) = next_approval(&mut rx).await;
    assert_eq!(preview.kind, ApprovalKind::ProdLogs);
    assert_eq!(preview.environment, Environment::Prod);
    assert!(
        preview.title.contains("Prod Kubernetes logs"),
        "{}",
        preview.title
    );
    assert!(k8s_state.lock().unwrap().log_requests.is_empty());
    reply.send(ApprovalDecision::Once).unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("must finish")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.evidence.len(), 1);
    let body = &outcome.evidence[0].body;
    assert!(body.contains("second line"), "{body}");
    assert!(!body.contains("abc123"), "{body}");
    assert!(body.contains("[REDACTED]"), "{body}");
    assert_eq!(k8s_state.lock().unwrap().log_requests.len(), 1);
}

#[tokio::test]
async fn prod_redis_get_requires_prod_data_approval_and_redacts_value() {
    let env = Environment::Prod;
    let profile = infra_profile("Prod Redis", ServiceKind::Redis, env);
    let redis_state = Arc::new(Mutex::new(FakeRedisState::new()));
    redis_state
        .lock()
        .unwrap()
        .keys
        .entry(0)
        .or_default()
        .insert(
            "session:1".to_string(),
            kv_text("{\"api_key\":\"supersecret\"}", Some(120), Some(24)),
        );
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeRedisFactory {
            shared: redis_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "redis_get",
            json!({"connection":"c1","key":"session:1","database":0}),
        )]),
        assistant_text("Read key [E1]."),
    ]);
    let request = make_request("Read cached session:1 value", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));

    let (_, preview, reply) = next_approval(&mut rx).await;
    assert_eq!(preview.kind, ApprovalKind::ProdDataRead);
    assert_eq!(preview.environment, Environment::Prod);
    assert!(preview.title.contains("session:1"), "{}", preview.title);
    assert_eq!(redis_state.lock().unwrap().get_calls, 0);
    reply.send(ApprovalDecision::Once).unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("must finish")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.evidence.len(), 1);
    let body = &outcome.evidence[0].body;
    assert!(body.contains("type: string"), "{body}");
    assert!(body.contains("ttl: 120s"), "{body}");
    assert!(body.contains("size: 24 bytes"), "{body}");
    assert!(!body.contains("supersecret"), "{body}");
    assert!(body.contains("[REDACTED]"), "{body}");
    assert_eq!(redis_state.lock().unwrap().get_calls, 1);
}

#[tokio::test]
async fn never_send_row_values_blocks_redis_get_and_s3_read_text_without_provider_calls() {
    let env = Environment::Dev;
    let redis_profile = infra_profile("Redis", ServiceKind::Redis, env);
    let bucket_profile = infra_profile("MinIO", ServiceKind::Minio, env);
    let redis_state = Arc::new(Mutex::new(FakeRedisState::new()));
    redis_state
        .lock()
        .unwrap()
        .keys
        .entry(0)
        .or_default()
        .insert(
            "secret".to_string(),
            kv_text("password=hunter2", None, Some(15)),
        );
    let bucket_state = Arc::new(Mutex::new(
        FakeBucketState::new(&["docs"]).with_text_object("docs", "secret.txt", "password=hunter2"),
    ));
    let (scope, registry) = build_infra_scope(
        env,
        vec![redis_profile, bucket_profile],
        vec![
            Arc::new(FakeRedisFactory {
                shared: redis_state.clone(),
            }),
            Arc::new(FakeBucketFactory {
                shared: bucket_state.clone(),
            }),
        ],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_1",
                "redis_get",
                json!({"connection":"c1","key":"secret"}),
            ),
            (
                "call_2",
                "s3_read_text",
                json!({"connection":"c2","bucket":"docs","key":"secret.txt"}),
            ),
        ]),
        assistant_text("Blocked by policy."),
    ]);
    let mut request = make_request("Check the cached value and object text", scope, registry);
    request.policy.never_send_row_values = true;
    let (result, events) = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_events(transport, request, ToolCallingSupport::Native),
    )
    .await
    .expect("must not hang");
    let outcome = result.unwrap();
    assert!(outcome.evidence.is_empty());
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 2);
    assert!(
        failures
            .iter()
            .all(|message| message.contains("never send row values")),
        "{failures:?}"
    );
    assert_eq!(redis_state.lock().unwrap().get_calls, 0);
    assert_eq!(bucket_state.lock().unwrap().get_calls, 0);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
}

#[test]
fn tool_definitions_are_advertised_for_service_kinds_in_scope() {
    let env = Environment::Dev;
    let queue_profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let queue_state = Arc::new(Mutex::new(FakeQueueState::new("/", Vec::new())));
    let (scope, _registry) = build_infra_scope(
        env,
        vec![queue_profile],
        vec![Arc::new(FakeQueueFactory {
            shared: queue_state,
        })],
    );
    let names = crate::tools::definitions(&scope)
        .into_iter()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    assert!(names.contains(&"list_connections".to_string()));
    assert!(names.contains(&"queue_list".to_string()));
    assert!(names.contains(&"queue_describe".to_string()));
    assert!(names.contains(&"queue_peek".to_string()));
    assert!(!names.contains(&"sql_probe".to_string()));
    assert!(!names.contains(&"k8s_find".to_string()));
    assert!(!names.contains(&"redis_get".to_string()));
    assert!(!names.contains(&"s3_read_text".to_string()));
    assert!(!names.contains(&"ci_build_log".to_string()));
}

#[tokio::test]
async fn non_sql_tools_cover_redis_s3_and_jenkins_with_redaction_and_k8s_fallback() {
    let env = Environment::Dev;
    let redis_profile = infra_profile("Redis", ServiceKind::Redis, env);
    let bucket_profile = infra_profile("MinIO", ServiceKind::Minio, env);
    let jenkins_profile = infra_profile("Jenkins", ServiceKind::Jenkins, env);
    let k8s_profile = infra_profile("Cluster", ServiceKind::Kubernetes, env);
    let redis_state = Arc::new(Mutex::new(FakeRedisState::new()));
    {
        let mut state = redis_state.lock().unwrap();
        state
            .keys
            .entry(0)
            .or_default()
            .insert("user:1".to_string(), kv_text("alice", Some(60), Some(5)));
        state
            .keys
            .entry(0)
            .or_default()
            .insert("other".to_string(), kv_text("bob", None, Some(3)));
    }
    let bucket_state = Arc::new(Mutex::new(
        FakeBucketState::new(&["docs", "logs"]).with_text_object(
            "docs",
            "README.md",
            "hello object",
        ),
    ));
    let jenkins_state = Arc::new(Mutex::new(
        FakeJenkinsState::default()
            .with_job(JobSummary {
                name: "deploy".to_string(),
                full_name: "team/deploy".to_string(),
                is_folder: false,
                status: BuildStatus::Success,
                last_build: Some(18),
            })
            .with_build(
                "team/deploy",
                BuildSummary {
                    number: 18,
                    status: BuildStatus::Success,
                    building: false,
                    timestamp_ms: Some(1_700_000_000_000),
                    duration_ms: Some(1_000),
                    display_name: None,
                },
            )
            .with_logs(
                "team/deploy",
                18,
                &["build started", "token=abc123", "done"],
            ),
    ));
    let mut k8s_inner = FakeK8sState::new(vec![k8s_summary(
        ResourceKind::Pod,
        "default",
        "api-0",
        "Running",
        StatusLevel::Ok,
        Some("1/1 · 0 restarts"),
    )]);
    if let Some(pod) = k8s_inner.resources.first_mut() {
        pod.reference.namespace = Some("default".to_string());
    }
    k8s_inner.list_all_unsupported = true;
    let k8s_state = Arc::new(Mutex::new(k8s_inner));
    let (scope, registry) = build_infra_scope(
        env,
        vec![redis_profile, bucket_profile, jenkins_profile, k8s_profile],
        vec![
            Arc::new(FakeRedisFactory {
                shared: redis_state.clone(),
            }),
            Arc::new(FakeBucketFactory {
                shared: bucket_state.clone(),
            }),
            Arc::new(FakeJenkinsFactory {
                shared: jenkins_state.clone(),
            }),
            Arc::new(FakeK8sFactory { shared: k8s_state }),
        ],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_1",
                "redis_scan",
                json!({"connection":"c1","pattern":"user:*","count":10}),
            ),
            (
                "call_2",
                "redis_info",
                json!({"connection":"c1","section":"server"}),
            ),
        ]),
        assistant_tools(&[
            (
                "call_3",
                "s3_list",
                json!({"connection":"c2","bucket":"docs","prefix":"READ"}),
            ),
            (
                "call_4",
                "ci_list_jobs",
                json!({"connection":"c3","folder":"team","filter":"deploy"}),
            ),
            (
                "call_5",
                "k8s_find",
                json!({"connection":"c4","kind":"pods"}),
            ),
        ]),
        assistant_tools(&[
            (
                "call_6",
                "ci_list_builds",
                json!({"connection":"c3","job":"team/deploy","limit":5}),
            ),
            (
                "call_7",
                "ci_build_log",
                json!({"connection":"c3","job":"team/deploy","number":18,"tail":10}),
            ),
            ("call_8", "s3_list", json!({"connection":"c2"})),
        ]),
        assistant_text("All non-SQL tools worked [E1][E2][E3][E4][E5][E6][E7][E8]."),
    ]);
    let request = make_request(
        "Inspect cached user keys, docs objects, deploy history and api pods",
        scope,
        registry,
    );
    let (result, _events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 8);
    assert!(
        outcome.evidence[0].body.contains("user:1"),
        "{}",
        outcome.evidence[0].body
    );
    assert!(
        outcome.evidence[1].body.contains("redis_version:7.2.0"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        !outcome.evidence[1].body.contains("password=secret"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        outcome.evidence[1].body.contains("[REDACTED]"),
        "{}",
        outcome.evidence[1].body
    );
    assert!(
        outcome.evidence[2].body.contains("README.md"),
        "{}",
        outcome.evidence[2].body
    );
    assert!(
        outcome.evidence[3].body.contains("team/deploy"),
        "{}",
        outcome.evidence[3].body
    );
    assert!(
        outcome.evidence[4].body.contains("api-0"),
        "{}",
        outcome.evidence[4].body
    );
    assert!(
        outcome.evidence[5].body.contains("#18"),
        "{}",
        outcome.evidence[5].body
    );
    assert!(
        outcome.evidence[6].body.contains("build started"),
        "{}",
        outcome.evidence[6].body
    );
    assert!(
        !outcome.evidence[6].body.contains("abc123"),
        "{}",
        outcome.evidence[6].body
    );
    assert!(outcome.evidence[6].body.contains("[REDACTED]"));
    assert!(
        outcome.evidence[7].body.contains("docs") && outcome.evidence[7].body.contains("logs"),
        "{}",
        outcome.evidence[7].body
    );
    assert_eq!(redis_state.lock().unwrap().info_calls, 1);
    assert_eq!(jenkins_state.lock().unwrap().log_requests.len(), 1);
    assert_eq!(
        jenkins_state.lock().unwrap().job_folders,
        vec![Some("team".to_string())]
    );
}

#[tokio::test]
async fn sql_list_tables_and_wildcard_schema_search_return_grouped_tables() {
    let env = Environment::Dev;
    let mut config = FakeSqlConfig::new(Dialect::Postgres);
    config.tables = vec![
        table("public", "players"),
        TableRef {
            schema: Some("public".to_string()),
            name: "v_players".to_string(),
            kind: "view".to_string(),
            row_estimate: None,
        },
        table("analytics", "matches"),
    ];
    let (scope, registry, shared) = scope_and_registry(env, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_1",
                "sql_list_tables",
                json!({"connection":"c1","limit":2}),
            ),
            (
                "call_2",
                "sql_search_schema",
                json!({"connection":"c1","terms":[]}),
            ),
            (
                "call_3",
                "sql_search_schema",
                json!({"connection":"c1","terms":["%"]}),
            ),
        ]),
        assistant_text("Tables listed [E1][E2][E3]."),
    ]);
    let request = make_request("Describe tables & relationships", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert!(
        failed_messages(&events).is_empty(),
        "{:?}",
        failed_messages(&events)
    );
    assert_eq!(outcome.evidence.len(), 3);

    let listed = &outcome.evidence[0];
    assert!(listed.title.contains("Tables on c1"), "{}", listed.title);
    assert!(listed.truncated);
    assert!(listed.body.contains("schema analytics:"), "{}", listed.body);
    assert!(listed.body.contains("matches (table)"), "{}", listed.body);
    assert!(listed.body.contains("schema public:"), "{}", listed.body);
    assert!(listed.body.contains("players (table)"), "{}", listed.body);
    assert!(
        listed.body.contains("1 more tables/views omitted"),
        "{}",
        listed.body
    );
    assert!(!listed.body.contains("v_players (view)"), "{}", listed.body);

    for evidence in &outcome.evidence[1..] {
        assert!(evidence.title.contains("all tables"), "{}", evidence.title);
        for needle in ["matches (table)", "players (table)", "v_players (view)"] {
            assert!(evidence.body.contains(needle), "{}", evidence.body);
        }
        assert!(
            !evidence.body.contains("matching columns"),
            "{}",
            evidence.body
        );
    }
    assert!(shared.executed.lock().unwrap().is_empty());
}

#[tokio::test]
async fn queue_peek_is_blocked_by_never_send_row_values_without_provider_calls() {
    let env = Environment::Dev;
    let profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let queue_state = Arc::new(Mutex::new(FakeQueueState::new(
        "/",
        vec![queue_info("/", "jobs", 1, 1, 0, None, None, "classic")],
    )));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeQueueFactory {
            shared: queue_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "queue_peek",
            json!({"connection":"c1","vhost":"/","name":"jobs","count":1}),
        )]),
        assistant_text("Blocked."),
    ]);
    let mut request = make_request("Read message payloads from jobs", scope, registry);
    request.policy.never_send_row_values = true;
    let (result, events) = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_events(transport, request, ToolCallingSupport::Native),
    )
    .await
    .expect("must not wait for approval");
    let outcome = result.unwrap();
    assert!(outcome.evidence.is_empty());
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].contains("never send row values"),
        "{}",
        failures[0]
    );
    assert!(failures[0].contains("queue_peek"), "{}", failures[0]);
    let state = queue_state.lock().unwrap();
    assert_eq!(state.describe_calls, 0);
    assert_eq!(state.peek_calls, 0);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
}

#[tokio::test]
async fn queue_peek_blocks_unknown_type_and_unsupported_details_before_approval() {
    let env = Environment::Dev;
    let profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let mut info = queue_info("/", "mystery-jobs", 1, 1, 0, None, None, "classic");
    info.queue_type = None;
    let unknown_state = Arc::new(Mutex::new(FakeQueueState::new("/", vec![info])));
    let (unknown_scope, unknown_registry) = build_infra_scope(
        env,
        vec![profile.clone()],
        vec![Arc::new(FakeQueueFactory {
            shared: unknown_state.clone(),
        })],
    );
    let unknown_transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "queue_peek",
            json!({"connection":"c1","vhost":"/","name":"mystery-jobs"}),
        )]),
        assistant_text("Blocked."),
    ]);
    let unknown_request = make_request("Peek mystery-jobs", unknown_scope, unknown_registry);
    let (unknown_result, unknown_events) = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_events(
            unknown_transport,
            unknown_request,
            ToolCallingSupport::Native,
        ),
    )
    .await
    .expect("must not wait for approval");
    assert!(unknown_result.unwrap().evidence.is_empty());
    let unknown_failures = failed_messages(&unknown_events);
    assert_eq!(unknown_failures.len(), 1);
    assert!(
        unknown_failures[0].contains("unknown") && unknown_failures[0].contains("classic"),
        "{}",
        unknown_failures[0]
    );
    assert_eq!(unknown_state.lock().unwrap().describe_calls, 1);
    assert_eq!(unknown_state.lock().unwrap().peek_calls, 0);
    assert!(
        !unknown_events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );

    let unsupported_state = Arc::new(Mutex::new(FakeQueueState::new(
        "/",
        vec![queue_info("/", "jobs", 1, 1, 0, None, None, "classic")],
    )));
    unsupported_state.lock().unwrap().describe_unsupported = true;
    let (unsupported_scope, unsupported_registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeQueueFactory {
            shared: unsupported_state.clone(),
        })],
    );
    let unsupported_transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "queue_peek",
            json!({"connection":"c1","vhost":"/","name":"jobs"}),
        )]),
        assistant_text("Blocked."),
    ]);
    let unsupported_request = make_request("Peek jobs", unsupported_scope, unsupported_registry);
    let (unsupported_result, unsupported_events) = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_events(
            unsupported_transport,
            unsupported_request,
            ToolCallingSupport::Native,
        ),
    )
    .await
    .expect("must not wait for approval");
    assert!(unsupported_result.unwrap().evidence.is_empty());
    let unsupported_failures = failed_messages(&unsupported_events);
    assert_eq!(unsupported_failures.len(), 1);
    assert!(
        unsupported_failures[0].contains("queue details are not supported"),
        "{}",
        unsupported_failures[0]
    );
    assert_eq!(unsupported_state.lock().unwrap().peek_calls, 0);
    assert!(
        !unsupported_events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
}

#[tokio::test]
async fn redis_scan_follows_cursors_across_pages_and_reports_remaining_keys() {
    let env = Environment::Dev;
    let profile = infra_profile("Redis", ServiceKind::Redis, env);
    let redis_state = Arc::new(Mutex::new(FakeRedisState::new()));
    {
        let mut state = redis_state.lock().unwrap();
        state.scan_page_size = Some(1);
        let keys = state.keys.entry(0).or_default();
        for index in 1..=5 {
            keys.insert(format!("user:{index}"), kv_text("v", None, Some(1)));
        }
    }
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeRedisFactory {
            shared: redis_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_1",
                "redis_scan",
                json!({"connection":"c1","pattern":"user:*","count":3}),
            ),
            (
                "call_2",
                "redis_scan",
                json!({"connection":"c1","pattern":"user:*","count":10}),
            ),
        ]),
        assistant_text("Scanned [E1][E2]."),
    ]);
    let request = make_request("List cached user keys", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    assert!(failed_messages(&events).is_empty());
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 2);

    let partial = &outcome.evidence[0];
    for index in 1..=3 {
        assert!(
            partial.body.contains(&format!("user:{index}")),
            "{}",
            partial.body
        );
    }
    assert!(!partial.body.contains("user:4"), "{}", partial.body);
    assert!(
        partial
            .body
            .contains("more keys remain beyond scanned portion"),
        "{}",
        partial.body
    );
    assert!(partial.truncated);

    let complete = &outcome.evidence[1];
    for index in 1..=5 {
        assert!(
            complete.body.contains(&format!("user:{index}")),
            "{}",
            complete.body
        );
    }
    assert!(
        !complete.body.contains("more keys remain"),
        "{}",
        complete.body
    );
    assert!(!complete.truncated);
    assert_eq!(redis_state.lock().unwrap().scan_calls, 8);
}

#[tokio::test]
async fn redis_get_redacts_sensitive_key_names_and_hash_fields() {
    let env = Environment::Dev;
    let profile = infra_profile("Redis", ServiceKind::Redis, env);
    let redis_state = Arc::new(Mutex::new(FakeRedisState::new()));
    {
        let mut state = redis_state.lock().unwrap();
        let keys = state.keys.entry(0).or_default();
        keys.insert("db:password".to_string(), kv_text("hunter2", None, Some(7)));
        let mut hash = KvValue::new(
            CellValue::text(r#"{"user":"alice","password":"hunter2","api_key":"abc123"}"#),
            "hash",
        );
        hash.item_count = Some(3);
        keys.insert("users:profile".to_string(), hash);
    }
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeRedisFactory {
            shared: redis_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_1",
                "redis_get",
                json!({"connection":"c1","key":"db:password"}),
            ),
            (
                "call_2",
                "redis_get",
                json!({"connection":"c1","key":"users:profile"}),
            ),
        ]),
        assistant_text("Read [E1][E2]."),
    ]);
    let request = make_request("Read cached key values", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    assert!(failed_messages(&events).is_empty());
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 2);

    let sensitive_key = &outcome.evidence[0].body;
    assert!(sensitive_key.contains("size: 7 bytes"), "{sensitive_key}");
    assert!(
        sensitive_key.contains("value:\n[REDACTED]"),
        "{sensitive_key}"
    );
    assert!(!sensitive_key.contains("hunter2"), "{sensitive_key}");

    let hash = &outcome.evidence[1].body;
    assert!(hash.contains("alice"), "{hash}");
    assert!(hash.contains("item_count: 3"), "{hash}");
    assert!(!hash.contains("collection_size"), "{hash}");
    assert!(!hash.contains("size: 3 bytes"), "{hash}");
    assert!(!hash.contains("hunter2"), "{hash}");
    assert!(!hash.contains("abc123"), "{hash}");
    assert!(hash.contains("[REDACTED]"), "{hash}");
}

#[tokio::test]
async fn mongo_metadata_tools_list_databases_collections_and_indexes() {
    let env = Environment::Dev;
    let profile = infra_profile("MongoDB", ServiceKind::MongoDb, env);
    let mongo_state = Arc::new(Mutex::new(FakeMongoState::new(&["app", "admin"])));
    {
        let mut state = mongo_state.lock().unwrap();
        state.collections.insert(
            "app".to_string(),
            vec![
                CollectionRef {
                    name: "users".to_string(),
                    collection_type: CollectionType::Collection,
                    doc_count_estimate: Some(12_430),
                },
                CollectionRef {
                    name: "active_users".to_string(),
                    collection_type: CollectionType::View,
                    doc_count_estimate: None,
                },
                CollectionRef {
                    name: "events".to_string(),
                    collection_type: CollectionType::TimeSeries,
                    doc_count_estimate: None,
                },
                CollectionRef {
                    name: "archive".to_string(),
                    collection_type: CollectionType::Other("archive".to_string()),
                    doc_count_estimate: Some(5),
                },
            ],
        );
        state.indexes.insert(
            ("app".to_string(), "users".to_string()),
            vec![
                CollectionIndexInfo {
                    name: "_id_".to_string(),
                    keys: vec![("_id".to_string(), "1".to_string())],
                    unique: true,
                    sparse: false,
                    ttl_seconds: None,
                    partial_filter_ejson: None,
                },
                CollectionIndexInfo {
                    name: "email_1".to_string(),
                    keys: vec![
                        ("email".to_string(), "1".to_string()),
                        ("tier".to_string(), "-1".to_string()),
                    ],
                    unique: true,
                    sparse: true,
                    ttl_seconds: Some(3600),
                    partial_filter_ejson: Some(r#"{"active":true}"#.to_string()),
                },
            ],
        );
    }
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeMongoFactory {
            shared: mongo_state.clone(),
        })],
    );
    let names = crate::tools::definitions(&scope)
        .into_iter()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    for tool in [
        "mongo_list_databases",
        "mongo_list_collections",
        "mongo_list_indexes",
        "mongo_find",
    ] {
        assert!(
            names.contains(&tool.to_string()),
            "missing {tool}: {names:?}"
        );
    }
    assert!(!names.contains(&"mongo_aggregate".to_string()));
    assert!(!names.contains(&"mongo_insert".to_string()));

    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            ("call_1", "mongo_list_databases", json!({"connection":"c1"})),
            (
                "call_2",
                "mongo_list_collections",
                json!({"connection":"c1","database":"app","filter":"user"}),
            ),
            (
                "call_3",
                "mongo_list_indexes",
                json!({"connection":"c1","database":"app","collection":"users"}),
            ),
        ]),
        assistant_text("Mongo metadata read [E1][E2][E3]."),
    ]);
    let request = make_request("List MongoDB collections and indexes", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    assert!(
        failed_messages(&events).is_empty(),
        "{:?}",
        failed_messages(&events)
    );
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 3);

    let databases = &outcome.evidence[0].body;
    assert!(databases.contains("app"), "{databases}");
    assert!(databases.contains("admin"), "{databases}");

    let collections = &outcome.evidence[1].body;
    assert!(
        collections.contains("users | collection | 12430"),
        "{collections}"
    );
    assert!(
        collections.contains("active_users | view | -"),
        "{collections}"
    );
    assert!(!collections.contains("events"), "{collections}");
    assert!(!collections.contains("archive"), "{collections}");

    let indexes = &outcome.evidence[2].body;
    assert!(indexes.contains("_id_"), "{indexes}");
    assert!(indexes.contains("email_1"), "{indexes}");
    assert!(indexes.contains("email (1), tier (-1)"), "{indexes}");
    assert!(indexes.contains("unique: true"), "{indexes}");
    assert!(indexes.contains("sparse: true"), "{indexes}");
    assert!(indexes.contains("ttl: 3600s"), "{indexes}");
    assert!(indexes.contains("partial_filter"), "{indexes}");
    assert!(indexes.contains(r#"{"active":true}"#), "{indexes}");

    let state = mongo_state.lock().unwrap();
    assert_eq!(state.list_databases_calls, 1);
    assert_eq!(state.list_collections_calls, 1);
    assert_eq!(state.list_indexes_calls, 1);
    assert_eq!(state.find_calls, 0);
    assert_eq!(state.connected_read_only, vec![true]);
}

#[tokio::test]
async fn mongo_list_indexes_omits_partial_filter_when_never_send_row_values() {
    let env = Environment::Dev;
    let profile = infra_profile("MongoDB", ServiceKind::MongoDb, env);
    let mongo_state = Arc::new(Mutex::new(FakeMongoState::new(&["app"])));
    {
        let mut state = mongo_state.lock().unwrap();
        state.collections.insert(
            "app".to_string(),
            vec![CollectionRef {
                name: "users".to_string(),
                collection_type: CollectionType::Collection,
                doc_count_estimate: Some(3),
            }],
        );
        state.indexes.insert(
            ("app".to_string(), "users".to_string()),
            vec![CollectionIndexInfo {
                name: "email_1".to_string(),
                keys: vec![("email".to_string(), "1".to_string())],
                unique: true,
                sparse: false,
                ttl_seconds: Some(120),
                partial_filter_ejson: Some(r#"{"api_key":"literal-secret-123"}"#.to_string()),
            }],
        );
    }
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeMongoFactory {
            shared: mongo_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            ("call_1", "mongo_list_databases", json!({"connection":"c1"})),
            (
                "call_2",
                "mongo_list_collections",
                json!({"connection":"c1","database":"app"}),
            ),
            (
                "call_3",
                "mongo_list_indexes",
                json!({"connection":"c1","database":"app","collection":"users"}),
            ),
        ]),
        assistant_text("Metadata only [E1][E2][E3]."),
    ]);
    let mut request = make_request("Inspect MongoDB metadata", scope, registry);
    request.policy.never_send_row_values = true;
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    assert!(
        failed_messages(&events).is_empty(),
        "{:?}",
        failed_messages(&events)
    );
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 3);
    let indexes = &outcome.evidence[2].body;
    assert!(indexes.contains("email_1"), "{indexes}");
    assert!(indexes.contains("ttl: 120s"), "{indexes}");
    assert!(!indexes.contains("partial_filter"), "{indexes}");
    assert!(!indexes.contains("literal-secret-123"), "{indexes}");
    assert_eq!(mongo_state.lock().unwrap().find_calls, 0);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
}

#[tokio::test]
async fn never_send_row_values_blocks_mongo_find_before_provider_calls() {
    let env = Environment::Dev;
    let profile = infra_profile("MongoDB", ServiceKind::MongoDb, env);
    let mongo_state = Arc::new(Mutex::new(FakeMongoState::new(&["app"])));
    mongo_state.lock().unwrap().documents.insert(
        ("app".to_string(), "users".to_string()),
        vec![DocumentRow {
            canonical: r#"{"name":"alice","password":"hunter2"}"#.to_string(),
            relaxed: r#"{"name":"alice","password":"hunter2"}"#.to_string(),
            id: Some(r#"{"$oid":"1"}"#.to_string()),
        }],
    );
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeMongoFactory {
            shared: mongo_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "mongo_find",
            json!({"connection":"c1","database":"app","collection":"users"}),
        )]),
        assistant_text("Blocked."),
    ]);
    let mut request = make_request("Read MongoDB users", scope, registry);
    request.policy.never_send_row_values = true;
    let (result, events) = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_events(transport, request, ToolCallingSupport::Native),
    )
    .await
    .expect("must not wait for approval");
    let outcome = result.unwrap();
    assert!(outcome.evidence.is_empty());
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].contains("never send row values"),
        "{}",
        failures[0]
    );
    assert!(failures[0].contains("mongo_find"), "{}", failures[0]);
    assert!(
        failures[0].contains("mongo_list_indexes"),
        "{}",
        failures[0]
    );
    let state = mongo_state.lock().unwrap();
    assert_eq!(state.find_calls, 0);
    assert!(
        state.connected_read_only.is_empty(),
        "policy rejection must happen before connecting"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
}

#[tokio::test]
async fn mongo_find_rejects_forbidden_operators_before_provider_or_approval() {
    let env = Environment::Prod;
    let profile = infra_profile("Prod MongoDB", ServiceKind::MongoDb, env);
    let mongo_state = Arc::new(Mutex::new(FakeMongoState::new(&["app"])));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeMongoFactory {
            shared: mongo_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_1",
                "mongo_find",
                json!({
                    "connection":"c1",
                    "database":"app",
                    "collection":"users",
                    "filter": r#"{"$and":[{"profile":{"$where":"true"}}]}"#
                }),
            ),
            (
                "call_2",
                "mongo_find",
                json!({
                    "connection":"c1",
                    "database":"app",
                    "collection":"users",
                    "sort": r#"{"nested":[{"$function":{"body":"x"}}]}"#
                }),
            ),
            (
                "call_3",
                "mongo_find",
                json!({
                    "connection":"c1",
                    "database":"app",
                    "collection":"users",
                    "projection": r#"{"deep":{"$accumulator":{}}}"#
                }),
            ),
        ]),
        assistant_text("Rejected."),
    ]);
    let request = make_request("Read MongoDB users", scope, registry);
    let (result, events) = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_events(transport, request, ToolCallingSupport::Native),
    )
    .await
    .expect("must not wait for approval");
    let outcome = result.unwrap();
    assert!(outcome.evidence.is_empty());
    let failures = failed_messages(&events);
    assert_eq!(failures.len(), 3, "{failures:?}");
    assert!(
        failures
            .iter()
            .all(|message| message.contains("forbidden MongoDB operator")),
        "{failures:?}"
    );
    let state = mongo_state.lock().unwrap();
    assert_eq!(state.find_calls, 0);
    assert!(state.connected_read_only.is_empty());
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ApprovalRequired { .. }))
    );
}

#[tokio::test]
async fn mongo_find_defaults_and_clamps_limit() {
    let env = Environment::Dev;
    let profile = infra_profile("MongoDB", ServiceKind::MongoDb, env);
    let mongo_state = Arc::new(Mutex::new(FakeMongoState::new(&["app"])));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeMongoFactory {
            shared: mongo_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[
            (
                "call_1",
                "mongo_find",
                json!({"connection":"c1","database":"app","collection":"users"}),
            ),
            (
                "call_2",
                "mongo_find",
                json!({"connection":"c1","database":"app","collection":"users","limit":50}),
            ),
        ]),
        assistant_text("Found [E1][E2]."),
    ]);
    let request = make_request("Read MongoDB users", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    assert!(
        failed_messages(&events).is_empty(),
        "{:?}",
        failed_messages(&events)
    );
    assert_eq!(result.unwrap().evidence.len(), 2);
    let state = mongo_state.lock().unwrap();
    assert_eq!(state.find_limits, vec![10, 20]);
    assert_eq!(state.find_calls, 2);
    assert!(
        state
            .last_find
            .as_ref()
            .is_some_and(|request| request.read_only),
        "mongo_find must request a read-only provider operation"
    );
    assert!(state.connected_read_only.iter().all(|read_only| *read_only));
    assert_eq!(state.aggregate_calls, 0);
}

#[tokio::test]
async fn prod_mongo_find_requires_prod_data_read_approval_and_redacts_nested_fields() {
    let env = Environment::Prod;
    let profile = infra_profile("Prod MongoDB", ServiceKind::MongoDb, env);
    let mongo_state = Arc::new(Mutex::new(FakeMongoState::new(&["app"])));
    let document = r#"{
        "_id": "1",
        "name": "alice",
        "profile": {
            "email": "alice@example.com",
            "password": "hunter2",
            "nested": {"token": "tok-abc", "secret": "s3cr3t"}
        },
        "items": [{"api_key": "api-xyz", "qty": 2}],
        "note": "safe"
    }"#;
    mongo_state.lock().unwrap().documents.insert(
        ("app".to_string(), "users".to_string()),
        vec![DocumentRow {
            canonical: document.to_string(),
            relaxed: document.to_string(),
            id: Some(r#"{"$oid":"1"}"#.to_string()),
        }],
    );
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeMongoFactory {
            shared: mongo_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "mongo_find",
            json!({
                "connection":"c1",
                "database":"app",
                "collection":"users",
                "filter": r#"{"name":"alice"}"#,
                "sort": r#"{"name":1}"#,
                "projection": r#"{"profile":1,"name":1}"#
            }),
        )]),
        assistant_text("Read documents [E1]."),
    ]);
    let request = make_request("Read MongoDB users", scope, registry);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_agent(
        transport,
        request,
        ToolCallingSupport::Native,
        tx,
        CancellationToken::new(),
    ));

    let (_, preview, reply) = next_approval(&mut rx).await;
    assert_eq!(preview.kind, ApprovalKind::ProdDataRead);
    assert_eq!(preview.environment, Environment::Prod);
    assert!(
        preview.title.contains("Prod MongoDB documents"),
        "{}",
        preview.title
    );
    assert!(preview.title.contains("app.users"), "{}", preview.title);
    for expected in [
        "Database: app",
        "Collection: users",
        r#"Filter: {"name":"alice"}"#,
        r#"Sort: {"name":1}"#,
        r#"Projection: {"profile":1,"name":1}"#,
        "Limit: 10",
    ] {
        assert!(preview.detail.contains(expected), "{}", preview.detail);
    }
    {
        let state = mongo_state.lock().unwrap();
        assert_eq!(
            state.find_calls, 0,
            "provider is called only after approval"
        );
        assert!(state.connected_read_only.is_empty());
    }
    reply.send(ApprovalDecision::Once).unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("must finish")
        .unwrap()
        .unwrap();
    assert_eq!(outcome.evidence.len(), 1);
    let body = &outcome.evidence[0].body;
    assert!(body.contains("alice"), "{body}");
    assert!(!body.contains("alice@example.com"), "{body}");
    assert!(body.contains("safe"), "{body}");
    assert!(!body.contains("hunter2"), "{body}");
    assert!(!body.contains("tok-abc"), "{body}");
    assert!(!body.contains("s3cr3t"), "{body}");
    assert!(!body.contains("api-xyz"), "{body}");
    assert!(body.contains("[REDACTED]"), "{body}");
    let state = mongo_state.lock().unwrap();
    assert_eq!(state.find_calls, 1);
    let captured = state.last_find.as_ref().expect("find request captured");
    assert_eq!(captured.database, "app");
    assert_eq!(captured.collection, "users");
    assert_eq!(captured.limit, 10);
    assert_eq!(captured.filter.as_deref(), Some(r#"{"name":"alice"}"#));
    assert_eq!(captured.sort.as_deref(), Some(r#"{"name":1}"#));
    assert_eq!(
        captured.projection.as_deref(),
        Some(r#"{"profile":1,"name":1}"#)
    );
    assert!(captured.read_only);
    assert_eq!(state.connected_read_only, vec![true]);
}

#[tokio::test]
async fn casual_followup_does_not_trigger_evidence_pack() {
    let env = Environment::Dev;
    let queue_profile = infra_profile("RabbitMQ", ServiceKind::RabbitMq, env);
    let queue_state = Arc::new(Mutex::new(FakeQueueState::new(
        "/",
        vec![queue_info(
            "/",
            "orders",
            0,
            10,
            0,
            Some(0.0),
            None,
            "classic",
        )],
    )));
    let (scope, registry) = build_infra_scope(
        env,
        vec![queue_profile.clone()],
        vec![Arc::new(FakeQueueFactory {
            shared: queue_state.clone(),
        })],
    );
    let transport = FakeTransport::chats(vec![assistant_text("You're welcome!")]);
    let mut request = make_request("thanks", scope.clone(), registry.clone());
    assert!(!request.history.is_empty());
    request.focus = Some(AgentFocus::Queue {
        connection: queue_profile.id,
        vhost: Some("/".to_string()),
        queue: Some("orders".to_string()),
    });
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();
    assert_eq!(outcome.tool_calls, 0);
    assert!(outcome.evidence.is_empty());
    assert_eq!(queue_state.lock().unwrap().describe_calls, 0);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::ToolStarted { .. }))
    );
    let chats = transport.recorded_chats();
    let prompt = chats[0]
        .messages
        .last()
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default();
    assert_eq!(prompt, "thanks");
    assert!(!prompt.contains("evidence_pack"));

    // A later turn with explicit queue-incident intent still triggers collection.
    let explicit_transport = FakeTransport::chats(vec![assistant_text("Checking [E1].")]);
    let mut explicit_request = make_request("orders queue is stuck again", scope, registry);
    explicit_request.focus = Some(AgentFocus::Queue {
        connection: queue_profile.id,
        vhost: Some("/".to_string()),
        queue: Some("orders".to_string()),
    });
    let (explicit_result, _) = run_with_events(
        explicit_transport,
        explicit_request,
        ToolCallingSupport::Native,
    )
    .await;
    let explicit_outcome = explicit_result.unwrap();
    assert!(explicit_outcome.tool_calls >= 1);
    assert!(!explicit_outcome.evidence.is_empty());
}

#[tokio::test]
async fn k8s_find_falls_back_to_default_namespace_when_cluster_listing_is_forbidden() {
    let env = Environment::Dev;
    let profile = infra_profile("Cluster", ServiceKind::Kubernetes, env);
    let mut k8s_inner = FakeK8sState::new(vec![k8s_summary(
        ResourceKind::Pod,
        "default",
        "api-0",
        "Running",
        StatusLevel::Ok,
        Some("1/1 · 0 restarts"),
    )]);
    k8s_inner.list_all_auth_error = true;
    let k8s_state = Arc::new(Mutex::new(k8s_inner));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeK8sFactory { shared: k8s_state })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "k8s_find",
            json!({"connection":"c1","kind":"pods"}),
        )]),
        assistant_text("Found [E1]."),
    ]);
    let request = make_request("List pods", scope, registry);
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    assert!(failed_messages(&events).is_empty());
    let outcome = result.unwrap();
    assert_eq!(outcome.evidence.len(), 1);
    let body = &outcome.evidence[0].body;
    assert!(body.contains("not permitted"), "{body}");
    assert!(body.contains("default namespace"), "{body}");
    assert!(body.contains("api-0"), "{body}");
}

#[tokio::test]
async fn k8s_logs_tail_cap_keeps_newest_lines_with_prefix_headroom() {
    let env = Environment::Dev;
    let profile = infra_profile("Cluster", ServiceKind::Kubernetes, env);
    let lines = (0..150)
        .map(|index| format!("old-{index} {}", "x".repeat(80)))
        .chain(std::iter::once("NEWEST-LINE".to_string()))
        .collect::<Vec<_>>();
    let line_refs = lines.iter().map(String::as_str).collect::<Vec<_>>();
    let k8s_state = Arc::new(Mutex::new(
        FakeK8sState::new(Vec::new()).with_logs("api-0", false, &line_refs),
    ));
    let (scope, registry) = build_infra_scope(
        env,
        vec![profile],
        vec![Arc::new(FakeK8sFactory { shared: k8s_state })],
    );
    let transport = FakeTransport::chats(vec![
        assistant_tools(&[(
            "call_1",
            "k8s_logs",
            json!({"connection":"c1","kind":"pods","namespace":"prod","name":"api-0","tail":200}),
        )]),
        assistant_text("Logs read [E1]."),
    ]);
    let mut request = make_request("Show recent pod logs for api-0", scope, registry);
    request.limits.max_tool_result_bytes = 1024;
    let (result, events) = run_with_events(transport, request, ToolCallingSupport::Native).await;
    assert!(failed_messages(&events).is_empty());
    let outcome = result.unwrap();
    let evidence = &outcome.evidence[0];
    assert!(evidence.truncated);
    assert!(evidence.body.ends_with("NEWEST-LINE"), "{}", evidence.body);
    assert!(
        evidence.body.contains("earlier lines truncated"),
        "{}",
        evidence.body
    );
    assert!(!evidence.body.contains("old-0 "), "{}", evidence.body);
    assert!(
        evidence.body.len() <= 1024 - 256,
        "{} bytes",
        evidence.body.len()
    );
}

#[tokio::test]
async fn streamed_text_deltas_arrive_in_order_without_duplicate_final() {
    let config = FakeSqlConfig::new(Dialect::Postgres);
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats_with_deltas(vec![
        (
            assistant_tools(&[("call_1", "list_connections", json!({}))]),
            vec!["Checking ", "connections…"],
        ),
        (
            assistant_text("Answer in chunks."),
            vec!["Answer ", "in ", "chunks."],
        ),
    ]);
    let request = make_request("What connections are available?", scope, registry);
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(outcome.final_text, "Answer in chunks.");
    assert_eq!(outcome.iterations, 2);
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(
        text_deltas(&events),
        vec![
            "Checking ".to_string(),
            "connections…".to_string(),
            "\n\n".to_string(),
            "Answer ".to_string(),
            "in ".to_string(),
            "chunks.".to_string(),
        ],
        "streamed deltas must arrive in order, separated across iterations, and without a duplicate final"
    );
    assert_eq!(
        text_deltas(&events).concat(),
        "Checking connections…\n\nAnswer in chunks."
    );
    assert_eq!(transport.recorded_chats().len(), 2);
}

#[tokio::test]
async fn iteration_limit_summary_streams_deltas_without_duplication() {
    let config = FakeSqlConfig::new(Dialect::Postgres);
    let (scope, registry, _shared) =
        scope_and_registry(Environment::Dev, ServiceKind::Postgres, config);
    let transport = FakeTransport::chats_with_deltas(vec![
        (
            assistant_tools(&[("call_1", "list_connections", json!({}))]),
            Vec::new(),
        ),
        (
            assistant_text("Final summary from evidence [E1]."),
            vec!["Final ", "summary from evidence [E1]."],
        ),
    ]);
    let mut request = make_request("What connections are available?", scope, registry);
    request.limits.max_iterations = 1;
    let (result, events) =
        run_with_events(transport.clone(), request, ToolCallingSupport::Native).await;
    let outcome = result.unwrap();

    assert_eq!(outcome.iterations, 2);
    assert_eq!(outcome.final_text, "Final summary from evidence [E1].");
    let chats = transport.recorded_chats();
    assert_eq!(chats[1].tool_choice, Some(json!("none")));
    assert_eq!(
        text_deltas(&events),
        vec![
            "Final ".to_string(),
            "summary from evidence [E1].".to_string()
        ]
    );
}
