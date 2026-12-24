//! Headless AI agent contract shared between the UI and `kestrel-ai`.
//!
//! The agent is deliberately decoupled from GPUI and from any concrete provider: a run receives
//! a strict single-environment [`AgentScope`] with alias-addressed connections, a policy, limits,
//! and streams progress through [`AgentEvent`]. Concrete orchestration and tool execution live in
//! `kestrel-ai`.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::profile::{ConnectionProfile, Environment};
use crate::provider::ProviderRegistry;
use crate::secrets::SecretStore;
use crate::sql_guard::Dialect;

/// Whether the configured model/endpoint supports OpenAI-style tool calling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallingSupport {
    /// Not probed yet.
    #[default]
    Unknown,
    /// Tool calling is supported.
    Native,
    /// Tool calling is rejected by the endpoint/model; use the SQL-only fallback.
    Unsupported,
}

/// Strict single-environment connection scope for an agent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentScope {
    /// Environment every connection in this scope must belong to.
    pub environment: Environment,
    /// Profile id of the connection currently active in the UI, when any.
    pub active: Option<Uuid>,
    /// Alias-addressed connections available to the agent. Aliases are opaque to the model;
    /// hosts, ports, usernames and profile ids are never exposed through tool results.
    pub connections: Vec<ScopedConnection>,
}

/// One connection exposed to the agent under an opaque alias.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedConnection {
    /// Short alias used by the model (`c1`, `c2`, ...).
    pub alias: String,
    /// Persisted connection profile.
    pub profile: ConnectionProfile,
    /// Active database/catalog for this connection, when one is selected.
    pub database: Option<String>,
}

/// Role of a previous conversation turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    /// User message.
    User,
    /// Assistant answer.
    Assistant,
}

/// One previous conversation turn replayed to the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurn {
    /// Who authored the turn.
    pub role: ChatRole,
    /// Message text.
    pub text: String,
}

/// One redacted conversation turn persisted in local Copilot history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCopilotTurn {
    /// Who authored the turn.
    pub role: ChatRole,
    /// Redacted message text.
    #[serde(default)]
    pub text: String,
    /// Redacted one-line summaries of the tools used in this turn.
    #[serde(default)]
    pub tool_summaries: Vec<String>,
}

/// One redacted local Copilot conversation persisted for later review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedCopilotConversation {
    /// Stable conversation identifier.
    pub id: String,
    /// Environment scope the conversation belongs to.
    pub environment: Environment,
    /// Redacted conversation title.
    #[serde(default)]
    pub title: String,
    /// Last update time in Unix epoch milliseconds.
    #[serde(default)]
    pub updated_at_epoch_ms: u64,
    /// Conversation turns, oldest first.
    #[serde(default)]
    pub turns: Vec<SavedCopilotTurn>,
}

/// Optional UI focus context supplied with an agent request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentFocus {
    /// No specific focus.
    #[default]
    General,
    /// The user is looking at a SQL editor tab.
    Sql {
        /// Profile id of the focused connection.
        connection: Uuid,
        /// Focused database/catalog, when any.
        #[serde(default)]
        database: Option<String>,
        /// SQL currently in the editor, when any.
        #[serde(default)]
        sql: Option<String>,
        /// Error reported by the last failed execution, when any.
        #[serde(default)]
        error: Option<String>,
    },
    /// The user is looking at a RabbitMQ queue browser.
    Queue {
        /// Profile id of the focused connection.
        connection: Uuid,
        /// Focused virtual host, when any.
        #[serde(default)]
        vhost: Option<String>,
        /// Focused/selected queue name, when any.
        #[serde(default)]
        queue: Option<String>,
    },
    /// The user is looking at a Kubernetes resource view.
    Resource {
        /// Profile id of the focused connection.
        connection: Uuid,
        /// Resource kind (`Pod`, `Deployment`, ...), when any.
        #[serde(default, rename = "resource_kind")]
        kind: Option<String>,
        /// Focused namespace, when any.
        #[serde(default)]
        namespace: Option<String>,
        /// Focused resource name, when any.
        #[serde(default)]
        name: Option<String>,
    },
    /// The user is looking at a Redis key/value browser.
    Key {
        /// Profile id of the focused connection.
        connection: Uuid,
        /// Focused logical database index, when any.
        #[serde(default)]
        database: Option<String>,
        /// Focused/selected key, when any.
        #[serde(default)]
        key: Option<String>,
    },
    /// The user is looking at an object storage browser.
    Object {
        /// Profile id of the focused connection.
        connection: Uuid,
        /// Focused bucket, when any.
        #[serde(default)]
        bucket: Option<String>,
        /// Focused/selected object key, when any.
        #[serde(default)]
        key: Option<String>,
    },
    /// The user is looking at a CI/CD job/build browser.
    Build {
        /// Profile id of the focused connection.
        connection: Uuid,
        /// Focused/selected job path, when any.
        #[serde(default)]
        job: Option<String>,
        /// Focused build number, when any.
        #[serde(default)]
        number: Option<u64>,
    },
    /// The user is looking at a MongoDB collection browser.
    Document {
        /// Profile id of the focused connection.
        connection: Uuid,
        /// Focused database, when any.
        #[serde(default)]
        database: Option<String>,
        /// Focused collection, when any.
        #[serde(default)]
        collection: Option<String>,
    },
}

/// Conversation-level policy flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentPolicy {
    /// When true, row values must never be sent to the model; only metadata tools are allowed.
    pub never_send_row_values: bool,
    /// When true, the user already approved Prod SQL probes for this conversation.
    pub approved_prod_probes: bool,
    /// When true, the user already approved reading Prod logs for this conversation.
    pub approved_prod_logs: bool,
    /// When true, the user already approved reading Prod data values for this conversation.
    pub approved_prod_data: bool,
}

impl Default for AgentPolicy {
    fn default() -> Self {
        Self {
            never_send_row_values: true,
            approved_prod_probes: false,
            approved_prod_logs: false,
            approved_prod_data: false,
        }
    }
}

/// Runtime limits for an agent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLimits {
    /// Maximum number of agent loop iterations before a forced final summary call.
    pub max_iterations: usize,
    /// Maximum number of tool calls executed in one run.
    pub max_tool_calls: usize,
    /// Maximum number of tool calls executed concurrently.
    pub max_parallel_calls: usize,
    /// Per-tool-call timeout.
    pub tool_timeout: Duration,
    /// Overall run timeout.
    pub run_timeout: Duration,
    /// Maximum bytes for a single tool result sent back to the model.
    pub max_tool_result_bytes: usize,
    /// Maximum total bytes of tool results kept in the model context.
    pub max_total_tool_context_bytes: usize,
}

impl Default for AgentLimits {
    fn default() -> Self {
        Self {
            max_iterations: 12,
            max_tool_calls: 30,
            max_parallel_calls: 4,
            tool_timeout: Duration::from_secs(15),
            run_timeout: Duration::from_secs(300),
            max_tool_result_bytes: 8 * 1024,
            max_total_tool_context_bytes: 120 * 1024,
        }
    }
}

/// Input for one headless agent run.
pub struct AgentRequest {
    /// Previous conversation turns.
    pub history: Vec<ChatTurn>,
    /// Current user prompt.
    pub prompt: String,
    /// Optional editor focus context.
    pub focus: Option<AgentFocus>,
    /// Single-environment scope with alias-addressed connections.
    pub scope: AgentScope,
    /// Conversation policy.
    pub policy: AgentPolicy,
    /// Runtime limits.
    pub limits: AgentLimits,
    /// Provider registry used to open isolated read-only sessions.
    pub providers: Arc<ProviderRegistry>,
    /// Secret store used by providers to resolve credentials.
    pub secrets: Arc<dyn SecretStore>,
}

/// Kind of approval being requested from the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    /// A row-returning `sql_probe` on a Prod connection.
    ProdSqlProbe,
    /// Reading logs from a Prod connection (Kubernetes or Jenkins).
    ProdLogs,
    /// Reading row/value data from a Prod connection (Redis value or S3 object text).
    ProdDataRead,
    /// Peeking messages from a queue; always asks per call and never auto-approves.
    QueuePeek,
}

/// Exact action preview shown in an approval prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPreview {
    /// Approval category the UI maps to the relevant conversation-level flag.
    pub kind: ApprovalKind,
    /// Short title.
    pub title: String,
    /// Human-readable details (purpose, database, environment, ...).
    pub detail: String,
    /// Exact SQL that will be executed, when applicable.
    pub sql: Option<String>,
    /// Display name of the connection.
    pub connection_name: String,
    /// Environment of the connection.
    pub environment: Environment,
}

/// User decision for an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Allow this single call.
    Once,
    /// Allow this operation for the rest of the conversation.
    ThisConversation,
    /// Reject the call.
    Deny,
}

/// Verification status of a proposed SQL statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SqlVerification {
    /// Verified against the target database with an estimated execution plan.
    Verified,
    /// Could not be verified; contains the reason (for example missing SHOWPLAN permission).
    Unverified(String),
}

/// SQL statement proposed by the agent for the user to review or run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlProposal {
    /// Profile id of the target connection.
    pub connection: Uuid,
    /// Target database/catalog, when any.
    pub database: Option<String>,
    /// SQL dialect of the connection.
    pub dialect: Dialect,
    /// Proposed SQL text.
    pub sql: String,
    /// Human-readable explanation.
    pub explanation: String,
    /// Verification status.
    pub verification: SqlVerification,
}

/// One numbered piece of evidence gathered from a tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    /// Stable id (`E1`, `E2`, ...) the model cites.
    pub id: String,
    /// Connection the evidence came from, when connection-scoped.
    pub connection: Option<Uuid>,
    /// Short title.
    pub title: String,
    /// Rendered, redacted body.
    pub body: String,
    /// Whether the body was truncated or the underlying result was truncated.
    pub truncated: bool,
}

/// Streamed events emitted by an agent run.
#[derive(Debug)]
pub enum AgentEvent {
    /// Coarse progress status text.
    Status(String),
    /// A tool call started.
    ToolStarted {
        /// OpenAI tool call id.
        call_id: String,
        /// Human-readable label.
        label: String,
        /// Connection profile id, when the tool is connection-scoped.
        connection: Option<Uuid>,
    },
    /// A tool call succeeded and produced evidence.
    ToolFinished {
        /// OpenAI tool call id.
        call_id: String,
        /// Evidence produced by the tool.
        evidence: Evidence,
        /// Tool duration in milliseconds.
        elapsed_ms: u64,
    },
    /// A tool call failed with a model-visible or user-visible error.
    ToolFailed {
        /// OpenAI tool call id.
        call_id: String,
        /// Redacted error message.
        message: String,
    },
    /// The run needs user approval before it can continue.
    ApprovalRequired {
        /// OpenAI tool call id that triggered the approval.
        call_id: String,
        /// Preview of the action.
        preview: ApprovalPreview,
        /// Reply channel the UI must answer exactly once.
        reply: oneshot::Sender<ApprovalDecision>,
    },
    /// The agent proposed a verified SQL statement.
    SqlProposed(SqlProposal),
    /// Incremental final answer text (emitted once with the final answer).
    TextDelta(String),
}

/// Result of a completed agent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOutcome {
    /// Final assistant answer.
    pub final_text: String,
    /// Evidence gathered during the run, numbered in order.
    pub evidence: Vec<Evidence>,
    /// SQL proposals accepted during the run.
    pub proposals: Vec<SqlProposal>,
    /// Number of model calls made.
    pub iterations: usize,
    /// Number of tool calls executed.
    pub tool_calls: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_calling_support_defaults_and_serde() {
        assert_eq!(ToolCallingSupport::default(), ToolCallingSupport::Unknown);
        assert_eq!(
            serde_json::to_string(&ToolCallingSupport::Native).unwrap(),
            "\"native\""
        );
        assert_eq!(
            serde_json::to_string(&ToolCallingSupport::Unsupported).unwrap(),
            "\"unsupported\""
        );
        let back: ToolCallingSupport = serde_json::from_str("\"unknown\"").unwrap();
        assert_eq!(back, ToolCallingSupport::Unknown);
    }

    #[test]
    fn agent_limits_defaults_match_contract() {
        let limits = AgentLimits::default();
        assert_eq!(limits.max_iterations, 12);
        assert_eq!(limits.max_tool_calls, 30);
        assert_eq!(limits.max_parallel_calls, 4);
        assert_eq!(limits.tool_timeout, Duration::from_secs(15));
        assert_eq!(limits.run_timeout, Duration::from_secs(300));
        assert_eq!(limits.max_tool_result_bytes, 8 * 1024);
        assert_eq!(limits.max_total_tool_context_bytes, 120 * 1024);
    }

    #[test]
    fn agent_policy_defaults_to_metadata_only() {
        assert!(AgentPolicy::default().never_send_row_values);
        let policy: AgentPolicy = serde_json::from_str("{}").unwrap();
        assert!(policy.never_send_row_values);
        assert!(!policy.approved_prod_probes);
        assert!(!policy.approved_prod_logs);
        assert!(!policy.approved_prod_data);

        let explicit: AgentPolicy =
            serde_json::from_str(r#"{"never_send_row_values": false}"#).unwrap();
        assert!(!explicit.never_send_row_values);
    }

    #[test]
    fn extended_focus_approval_kind_and_preview_serde_roundtrip() {
        let focus = AgentFocus::Queue {
            connection: Uuid::nil(),
            vhost: Some("/".to_string()),
            queue: Some("jobs".to_string()),
        };
        let json = serde_json::to_string(&focus).unwrap();
        assert_eq!(serde_json::from_str::<AgentFocus>(&json).unwrap(), focus);

        let resource = AgentFocus::Resource {
            connection: Uuid::nil(),
            kind: Some("Pod".to_string()),
            namespace: Some("prod".to_string()),
            name: Some("api-0".to_string()),
        };
        let json = serde_json::to_string(&resource).unwrap();
        assert_eq!(serde_json::from_str::<AgentFocus>(&json).unwrap(), resource);

        let document = AgentFocus::Document {
            connection: Uuid::nil(),
            database: Some("shop".to_string()),
            collection: Some("orders".to_string()),
        };
        let json = serde_json::to_string(&document).unwrap();
        assert!(json.contains("\"kind\":\"document\""), "{json}");
        assert_eq!(serde_json::from_str::<AgentFocus>(&json).unwrap(), document);

        let preview = ApprovalPreview {
            kind: ApprovalKind::QueuePeek,
            title: "Peek queue".to_string(),
            detail: "Details".to_string(),
            sql: None,
            connection_name: "rabbit".to_string(),
            environment: Environment::Prod,
        };
        let json = serde_json::to_string(&preview).unwrap();
        assert_eq!(
            serde_json::from_str::<ApprovalPreview>(&json).unwrap(),
            preview
        );
        assert_eq!(
            serde_json::to_string(&ApprovalKind::ProdLogs).unwrap(),
            "\"prod_logs\""
        );
        assert_eq!(
            serde_json::to_string(&ApprovalKind::ProdDataRead).unwrap(),
            "\"prod_data_read\""
        );
    }

    #[test]
    fn focus_and_verification_serde_roundtrip() {
        let focus = AgentFocus::Sql {
            connection: Uuid::nil(),
            database: Some("app".to_string()),
            sql: Some("SELECT 1".to_string()),
            error: Some("boom".to_string()),
        };
        let json = serde_json::to_string(&focus).unwrap();
        let back: AgentFocus = serde_json::from_str(&json).unwrap();
        assert_eq!(back, focus);

        let general: AgentFocus = serde_json::from_str(r#"{"kind":"general"}"#).unwrap();
        assert_eq!(general, AgentFocus::General);

        let verified = SqlVerification::Verified;
        let json = serde_json::to_string(&verified).unwrap();
        assert_eq!(
            serde_json::from_str::<SqlVerification>(&json).unwrap(),
            verified
        );
        let unverified = SqlVerification::Unverified("no showplan".to_string());
        let json = serde_json::to_string(&unverified).unwrap();
        assert_eq!(
            serde_json::from_str::<SqlVerification>(&json).unwrap(),
            unverified
        );
    }

    #[test]
    fn saved_copilot_conversation_and_turn_serde_roundtrip() {
        let conversation = SavedCopilotConversation {
            id: "conv-1".to_string(),
            environment: Environment::Prod,
            title: "Investigate stuck queues".to_string(),
            updated_at_epoch_ms: 1_725_000_000_000,
            turns: vec![
                SavedCopilotTurn {
                    role: ChatRole::User,
                    text: "Why are queues stuck?".to_string(),
                    tool_summaries: Vec::new(),
                },
                SavedCopilotTurn {
                    role: ChatRole::Assistant,
                    text: "High unacked messages [E1].".to_string(),
                    tool_summaries: vec!["queue_list (rab) -> 2 queues".to_string()],
                },
            ],
        };
        let json = serde_json::to_string(&conversation).unwrap();
        let back: SavedCopilotConversation = serde_json::from_str(&json).unwrap();
        assert_eq!(back, conversation);
    }
}
