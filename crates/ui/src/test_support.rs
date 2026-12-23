//! Test doubles shared across UI tests.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use kestrel_core::provider::mpsc;
use kestrel_core::{
    AgentEvent, AgentOutcome, AgentRequest, AiAssistant, AiConfig, CancellationToken, CoreError,
    CoreResult, Environment, LogAnalysisRequest, LogAnalysisResponse, SavedCopilotConversation,
    SqlAssistRequest, SqlAssistResponse, SqlProposal, ToolCallingSupport,
};

/// Deterministic in-memory [`AiAssistant`] for UI tests.
pub struct TestAiAssistant {
    config: Mutex<AiConfig>,
    configured: AtomicBool,
    sql_requests: Mutex<Vec<SqlAssistRequest>>,
    log_requests: Mutex<Vec<LogAnalysisRequest>>,
    sql_response: Mutex<SqlAssistResponse>,
    log_response: Mutex<LogAnalysisResponse>,
    tool_calling_probe: Mutex<Result<ToolCallingSupport, String>>,
    agent_proposals: Mutex<Vec<SqlProposal>>,
    history: Mutex<Vec<SavedCopilotConversation>>,
}

impl TestAiAssistant {
    /// Creates a configured assistant with sample SQL and analysis responses.
    pub fn new() -> Self {
        let config = AiConfig {
            enabled: true,
            ..AiConfig::default()
        };
        Self {
            config: Mutex::new(config),
            configured: AtomicBool::new(true),
            sql_requests: Mutex::new(Vec::new()),
            log_requests: Mutex::new(Vec::new()),
            sql_response: Mutex::new(SqlAssistResponse {
                sql: Some("SELECT id, name FROM public.characters;".to_string()),
                explanation: "Demo AI explanation".to_string(),
            }),
            log_response: Mutex::new(LogAnalysisResponse {
                summary: "Demo summary".to_string(),
                root_cause: "Demo root cause".to_string(),
                suggested_actions: vec!["Demo action".to_string()],
            }),
            tool_calling_probe: Mutex::new(Ok(ToolCallingSupport::Native)),
            agent_proposals: Mutex::new(Vec::new()),
            history: Mutex::new(Vec::new()),
        }
    }

    /// Sets the SQL proposals emitted by [`AiAssistant::run_agent`].
    pub fn set_agent_proposals(&self, proposals: Vec<SqlProposal>) {
        *self
            .agent_proposals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = proposals;
    }

    /// Sets the result returned by [`AiAssistant::test_tool_calling`].
    pub fn set_tool_calling_probe(&self, result: Result<ToolCallingSupport, String>) {
        *self
            .tool_calling_probe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
    }

    /// Creates an assistant that reports itself as not configured.
    pub fn disabled() -> Self {
        let assistant = Self::new();
        assistant.configured.store(false, Ordering::Release);
        assistant
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .enabled = false;
        assistant
    }

    /// Sets the response returned by [`AiAssistant::assist_sql`].
    pub fn set_sql_response(&self, response: SqlAssistResponse) {
        *self
            .sql_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = response;
    }

    /// Sets the response returned by [`AiAssistant::analyze_logs`].
    pub fn set_log_response(&self, response: LogAnalysisResponse) {
        *self
            .log_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = response;
    }

    /// Requests recorded by [`AiAssistant::assist_sql`].
    pub fn sql_requests(&self) -> Vec<SqlAssistRequest> {
        self.sql_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Requests recorded by [`AiAssistant::analyze_logs`].
    pub fn log_requests(&self) -> Vec<LogAnalysisRequest> {
        self.log_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Seeds the in-memory saved Copilot history.
    pub fn seed_history(&self, conversations: Vec<SavedCopilotConversation>) {
        *self
            .history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = conversations;
    }

    /// Snapshot of the in-memory saved Copilot history.
    pub fn saved_conversations(&self) -> Vec<SavedCopilotConversation> {
        self.history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Toggles whether new conversations are accepted by the fake history store.
    pub fn set_save_history(&self, enabled: bool) {
        self.config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .save_history = enabled;
    }
}

impl Default for TestAiAssistant {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl AiAssistant for TestAiAssistant {
    fn is_configured(&self) -> bool {
        self.configured.load(Ordering::Acquire)
    }

    fn config(&self) -> AiConfig {
        self.config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    async fn update_config(
        &self,
        config: AiConfig,
        _new_api_key: Option<String>,
    ) -> CoreResult<()> {
        let enabled = config.enabled;
        *self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
        self.configured.store(enabled, Ordering::Release);
        Ok(())
    }

    async fn assist_sql(
        &self,
        request: SqlAssistRequest,
        cancel: CancellationToken,
    ) -> CoreResult<SqlAssistResponse> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        self.sql_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
        Ok(self
            .sql_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone())
    }

    async fn analyze_logs(
        &self,
        request: LogAnalysisRequest,
        cancel: CancellationToken,
    ) -> CoreResult<LogAnalysisResponse> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        self.log_requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
        Ok(self
            .log_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone())
    }

    async fn test_tool_calling(&self, cancel: CancellationToken) -> CoreResult<ToolCallingSupport> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let result = self
            .tool_calling_probe
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        match result {
            Ok(support) => {
                self.config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .tool_calling = support;
                Ok(support)
            }
            Err(message) => Err(CoreError::Provider(message)),
        }
    }

    async fn run_agent(
        &self,
        _request: AgentRequest,
        events: mpsc::UnboundedSender<AgentEvent>,
        cancel: CancellationToken,
    ) -> CoreResult<AgentOutcome> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let proposals = self
            .agent_proposals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if proposals.is_empty() {
            return Err(CoreError::Unsupported("agent mode is not supported"));
        }
        for proposal in &proposals {
            let _ = events.send(AgentEvent::SqlProposed(proposal.clone()));
        }
        let final_text = "Proposed SQL".to_string();
        let _ = events.send(AgentEvent::TextDelta(final_text.clone()));
        Ok(AgentOutcome {
            final_text,
            evidence: Vec::new(),
            proposals,
            iterations: 1,
            tool_calls: 0,
        })
    }

    fn load_history(&self) -> Vec<SavedCopilotConversation> {
        let mut conversations = self
            .history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        conversations
            .sort_by_key(|conversation| std::cmp::Reverse(conversation.updated_at_epoch_ms));
        conversations
    }

    async fn save_conversation(&self, conversation: SavedCopilotConversation) -> CoreResult<()> {
        let mut history = self
            .history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        history.retain(|existing| existing.id != conversation.id);
        history.push(conversation);
        Ok(())
    }

    async fn delete_conversation(&self, id: &str) -> CoreResult<()> {
        self.history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|existing| existing.id != id);
        Ok(())
    }

    async fn clear_history(&self) -> CoreResult<()> {
        self.history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        Ok(())
    }

    async fn clear_environment_history(&self, environment: Environment) -> CoreResult<()> {
        self.history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|existing| existing.environment != environment);
        Ok(())
    }
}
