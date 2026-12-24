//! Pure view-model types shared by the Copilot island modules.

use std::collections::VecDeque;

use kestrel_core::{ApprovalDecision, ApprovalPreview, Evidence, SqlProposal};
use tokio::sync::oneshot;
use uuid::Uuid;

/// User actions the Copilot island raises to the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopilotEvent {
    /// The user asked to close the island.
    CloseRequested,
    /// The user wants to configure the AI provider.
    OpenAiSettings,
    /// Insert proposed SQL into the target SQL console editor.
    InsertSql {
        /// Target connection profile id.
        connection: Uuid,
        /// Target database, when known.
        database: Option<String>,
        /// SQL text to insert.
        sql: String,
    },
    /// Run proposed SQL through the target SQL console guardrails.
    RunSql {
        /// Target connection profile id.
        connection: Uuid,
        /// Target database, when known.
        database: Option<String>,
        /// SQL text to run.
        sql: String,
    },
}

/// Lifecycle of one tool call shown in the trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolStepState {
    /// The tool call is in flight.
    Running,
    /// The tool call completed with evidence.
    Finished {
        /// Evidence produced by the tool.
        evidence: Evidence,
        /// Tool duration in milliseconds.
        elapsed_ms: u64,
    },
    /// The tool call failed.
    Failed(String),
}

/// One tool call row in the assistant turn trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolStepView {
    /// OpenAI tool call id.
    pub call_id: String,
    /// Human-readable label.
    pub label: String,
    /// Current lifecycle state.
    pub state: ToolStepState,
    /// Whether the evidence body is expanded.
    pub expanded: bool,
}

/// A pending approval prompt waiting for a user decision.
pub struct PendingApproval {
    /// OpenAI tool call id that triggered the approval.
    pub call_id: String,
    /// Exact action preview shown to the user.
    pub preview: ApprovalPreview,
    /// Reply channel answered exactly once when the user decides.
    pub reply: Option<oneshot::Sender<ApprovalDecision>>,
}

/// One message in the Copilot conversation.
#[allow(clippy::large_enum_variant)]
pub enum CopilotTurn {
    /// A message written by the user.
    User {
        /// Prompt text.
        text: String,
    },
    /// An assistant response with live progress, tool trace, proposals and final text.
    Assistant {
        /// Coarse progress status while the run is active.
        status: Option<String>,
        /// Live and completed tool calls.
        tool_steps: Vec<ToolStepView>,
        /// Pending production approvals, in the order they arrived.
        pending_approvals: VecDeque<PendingApproval>,
        /// Verified or unverified SQL proposals.
        proposals: Vec<SqlProposal>,
        /// Markdown response text.
        text: String,
        /// Error message when the run failed.
        error: Option<String>,
    },
}

impl CopilotTurn {
    /// Builds a user turn.
    pub fn user(text: impl Into<String>) -> Self {
        Self::User { text: text.into() }
    }

    /// Builds an empty assistant turn.
    pub fn assistant() -> Self {
        Self::Assistant {
            status: None,
            tool_steps: Vec::new(),
            pending_approvals: VecDeque::new(),
            proposals: Vec::new(),
            text: String::new(),
            error: None,
        }
    }

    /// Builds an assistant turn that failed before any model work started.
    pub fn assistant_error(error: impl Into<String>) -> Self {
        Self::Assistant {
            status: None,
            tool_steps: Vec::new(),
            pending_approvals: VecDeque::new(),
            proposals: Vec::new(),
            text: String::new(),
            error: Some(error.into()),
        }
    }
}
