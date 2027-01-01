//! Core domain models, traits, and storage for Kestrel.
//!
//! This crate is the only layer shared between the GPUI front end and the infrastructure
//! providers. It deliberately depends on no database, cloud or UI crate: the UI talks to providers
//! exclusively through the traits defined in [`provider`].

pub mod agent;
pub mod ai;
pub mod clickhouse_lex;
pub mod diagram;
pub mod document;
pub mod error;
pub mod export;
pub mod import;
pub mod log_level;
pub mod mongo_uri;
pub mod mysql_lex;
pub mod object_info;
pub mod plan;
pub mod profile;
pub mod provider;
pub mod resource;
pub mod role_ddl;
pub mod search_path;
pub mod secrets;
pub mod shell;
pub mod sql_admin;
pub mod sql_edit;
pub mod sql_guard;
pub mod sql_util;
pub mod ssh;
pub mod storage;
pub mod update;

pub use agent::{
    AgentEvent, AgentFocus, AgentLimits, AgentOutcome, AgentPolicy, AgentRequest, AgentScope,
    ApprovalDecision, ApprovalKind, ApprovalPreview, ChatRole, ChatTurn, Evidence,
    SavedCopilotConversation, SavedCopilotTurn, ScopedConnection, SqlProposal, SqlVerification,
    ToolCallingSupport,
};
pub use ai::{
    AI_API_KEY_SECRET, AiAssistant, AiConfig, LogAnalysisRequest, LogAnalysisResponse,
    SqlAssistMode, SqlAssistRequest, SqlAssistResponse,
};
pub use diagram::{
    DiagramColumn, DiagramRelation, DiagramSchema, DiagramScope, DiagramTable, MAX_DIAGRAM_TABLES,
    TableId,
};
pub use document::{
    CollectionIndexInfo, CollectionRef, CollectionType, DocumentAggregateRequest,
    DocumentFindRequest, DocumentPage, DocumentProvider, DocumentRow, pipeline_is_write,
};
pub use error::{CoreError, CoreResult};
pub use export::{CsvOptions, cell_to_json, csv_field, hex_bytes, write_csv, write_json};
pub use import::{ImportReport, ImportedConnection, SkippedConnection};
pub use log_level::LogLevel;
pub use mongo_uri::{
    append_query_param, database, has_userinfo, hosts, inject_userinfo, is_mongo_uri, is_srv_uri,
    query_param, split_userinfo,
};
pub use object_info::{ForeignKey, ObjectColumn, ObjectDetails, ObjectIndex, TriggerInfo};
pub use plan::{
    Bottleneck, DetailKind, ExecutionPlan, ExplainMode, ExplainRequest, MissingIndex, NodeId,
    NodeKind, PlanCost, PlanDetail, PlanFormat, PlanIo, PlanNode, PlanRows, PlanTime, PlanWarning,
    Severity, WarningKind, analyze_plan, parse_mssql_showplan, parse_mssql_showplans,
    parse_postgres_plan, pretty_raw, raw_only_plan,
};
pub use profile::{
    AuthKind, AuthMethod, ConnectionColor, ConnectionProfile, Environment, PROFILE_SCHEMA_VERSION,
    SecretKey, ServiceKind, SshAuth, SshTunnel, TlsMode,
};
pub use provider::{
    BuildCommit, BuildDetails, BuildParameter, BuildStatus, BuildSummary, CancellationToken,
    CellValue, CiCdProvider, ColumnMeta, ConnectionProvider, ExchangeInfo, JobSummary, KeyScanPage,
    KeyValueProvider, KvDatabase, KvTtl, KvValue, LogLine, LogRequest, LogStreamProvider,
    LogTarget, ObjectData, ObjectEntry, ObjectStorageProvider, PeekedMessage, ProfileField,
    ProviderFactory, ProviderRegistry, PublishOutcome, PublishRequest, QueryRequest,
    QueueBindingInfo, QueueConsumerInfo, QueueDetails, QueueInfo, QueueProvider, RoutineKind,
    RoutineRef, SequenceRef, SqlProvider, TableRef, TabularResult, TriggerOutcome, ensure_writable,
};
pub use resource::{
    ResourceDetail, ResourceKind, ResourceProvider, ResourceRef, ResourceSummary, StatusLevel,
};
pub use role_ddl::{
    PasswordSql, RoleFieldError, normalize_valid_until, role_change_sql, role_script,
    validate_role_change,
};
pub use secrets::{InMemorySecretStore, KeyringSecretStore, OverlaySecretStore, SecretStore};
pub use shell::ShellContext;
pub use sql_admin::{
    AdminObject, AdminObjectKind, AdminObjectList, ExistingPrivilege, GrantTarget,
    LinkedServerInfo, PrincipalDetails, PrincipalInfo, PrincipalPermission, Privilege,
    RoleAttributes, RoleChange, RoleDetails, RoleGrants, RoleInfo, RoleSpec, SecretText,
    SqlAdminProvider, TablespaceInfo,
};
pub use sql_edit::{
    CellEdit, EditBatch, EditColumn, EditOutcome, EditTarget, EditValue, Editability, ParsedTable,
    RowEdit, SingleTableQuery, UpdateStatement, ValueClass, build_update, compose_filter,
    key_predicate, mssql_convert_expression, mssql_convert_style, parse_single_table_query,
    single_table_select, validate_batch,
};
pub use sql_guard::{
    Dialect, enforce, enforce_dialect, ensure_explainable, ensure_read_only,
    ensure_read_only_dialect, is_read_only_dialect, split_batches,
};
pub use sql_util::{
    identifier_at, parse_object_name, quote_clickhouse_ident, quote_ident, quote_mysql_ident,
    quote_tsql_ident, select_preview, select_preview_dialect,
};
pub use ssh::{SshHostKey, SshHostKeyStore, SshStage};
pub use storage::{
    InMemoryProfileStore, JsonProfileStore, ProfileSecretChanges, ProfileService, ProfileStore,
    SecretChange,
};
pub use update::{
    AppliedUpdate, AvailableUpdate, DownloadProgress, InstallMode, StagedUpdate, UpdateService,
};
