//! AI assistant contract shared between the UI and the AI implementation crate.
//!
//! The UI only ever talks to [`AiAssistant`]; concrete HTTP/OpenAI-compatible clients live in
//! `kestrel-ai`. Secret material (the API key) is never part of [`AiConfig`]: it lives in the
//! [`SecretStore`](crate::SecretStore) under [`AI_API_KEY_SECRET`] / [`SecretKey::for_ai`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::agent::{
    AgentEvent, AgentOutcome, AgentRequest, SavedCopilotConversation, ToolCallingSupport,
};
use crate::error::{CoreError, CoreResult};
use crate::profile::{Environment, SecretKey};
use crate::provider::{CancellationToken, mpsc};
use crate::sql_guard::Dialect;

/// Keyring entry used for the default AI provider's API key.
pub const AI_API_KEY_SECRET: &str = "ai:default";

/// Returns `true` as the backward-compatible default for opt-out history saving.
fn default_true() -> bool {
    true
}

/// Non-secret AI provider settings persisted in `ai_settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    /// OpenAI-compatible API base URL, for example `https://api.openai.com/v1`.
    pub endpoint_url: String,
    /// Chat model name sent to the endpoint.
    pub model: String,
    /// Whether AI actions are allowed to issue requests.
    pub enabled: bool,
    /// Whether the configured endpoint/model supports OpenAI-style tool calling.
    #[serde(default)]
    pub tool_calling: ToolCallingSupport,
    /// When true, row values must never be sent to the AI model (metadata-only mode).
    #[serde(default = "default_true")]
    pub never_send_row_values: bool,
    /// Whether redacted Copilot conversations are saved locally for later review.
    #[serde(default = "default_true")]
    pub save_history: bool,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            endpoint_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            enabled: false,
            tool_calling: ToolCallingSupport::Unknown,
            never_send_row_values: true,
            save_history: true,
        }
    }
}

/// What the user wants the SQL assistant to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SqlAssistMode {
    /// Generate a new statement from a natural-language prompt.
    Generate,
    /// Repair the SQL that produced a query error.
    FixError,
    /// Explain an existing statement.
    Explain,
}

/// Input for a SQL assistant request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlAssistRequest {
    /// SQL dialect of the connection.
    pub dialect: Dialect,
    /// Operation the assistant should perform.
    pub mode: SqlAssistMode,
    /// User prompt or question.
    pub prompt: String,
    /// SQL currently in the editor, when available.
    pub current_sql: Option<String>,
    /// Error message returned by the last failed query, for [`SqlAssistMode::FixError`].
    pub error_message: Option<String>,
    /// Loaded table names that give the model schema context.
    pub schema_context: Vec<String>,
}

/// Result of a SQL assistant request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlAssistResponse {
    /// SQL returned by the model, when the request produced a statement.
    pub sql: Option<String>,
    /// Human-readable explanation or answer.
    pub explanation: String,
}

/// Input for a log root cause analysis request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogAnalysisRequest {
    /// Title of the log source (pod, build, ...).
    pub source_title: String,
    /// Log lines to analyze, in chronological order.
    pub lines: Vec<String>,
}

/// Structured root cause analysis returned by the AI assistant.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogAnalysisResponse {
    /// Short summary of what the logs show.
    pub summary: String,
    /// Most likely root cause of the observed failure.
    pub root_cause: String,
    /// Concrete next steps to investigate or remediate.
    pub suggested_actions: Vec<String>,
}

/// AI capabilities consumed by the UI.
///
/// Implementations must never block the GPUI thread in a way that makes the UI unresponsive:
/// network calls are async and observe `cancel`. Implementations also own persistence of the
/// non-secret [`AiConfig`] and resolution of the API key through the secret store.
#[async_trait]
pub trait AiAssistant: Send + Sync {
    /// Whether the assistant is enabled and has enough configuration to issue requests.
    fn is_configured(&self) -> bool;

    /// Current non-secret configuration.
    fn config(&self) -> AiConfig;

    /// Persists `config` and, when `new_api_key` contains a non-empty value, stores it in the
    /// secret backend under [`AI_API_KEY_SECRET`]. A blank/`None` key keeps the existing secret.
    async fn update_config(&self, config: AiConfig, new_api_key: Option<String>) -> CoreResult<()>;

    /// Generates, repairs or explains SQL.
    async fn assist_sql(
        &self,
        request: SqlAssistRequest,
        cancel: CancellationToken,
    ) -> CoreResult<SqlAssistResponse>;

    /// Performs a structured root cause analysis of log lines.
    async fn analyze_logs(
        &self,
        request: LogAnalysisRequest,
        cancel: CancellationToken,
    ) -> CoreResult<LogAnalysisResponse>;

    /// Probes whether the configured endpoint/model accepts tool-calling requests.
    async fn test_tool_calling(&self, cancel: CancellationToken) -> CoreResult<ToolCallingSupport> {
        let _ = cancel;
        Err(CoreError::Unsupported("tool calling test is not supported"))
    }

    /// Runs the headless tool-using agent and streams progress through `events`.
    async fn run_agent(
        &self,
        request: AgentRequest,
        events: mpsc::UnboundedSender<AgentEvent>,
        cancel: CancellationToken,
    ) -> CoreResult<AgentOutcome> {
        let _ = (request, events, cancel);
        Err(CoreError::Unsupported("agent mode is not supported"))
    }

    /// Loads saved redacted Copilot conversations, newest first.
    fn load_history(&self) -> Vec<SavedCopilotConversation> {
        Vec::new()
    }

    /// Persists one redacted Copilot conversation.
    async fn save_conversation(&self, _conversation: SavedCopilotConversation) -> CoreResult<()> {
        Ok(())
    }

    /// Deletes one saved Copilot conversation by id.
    async fn delete_conversation(&self, _id: &str) -> CoreResult<()> {
        Ok(())
    }

    /// Deletes every saved Copilot conversation.
    async fn clear_history(&self) -> CoreResult<()> {
        Ok(())
    }

    /// Deletes every saved Copilot conversation scoped to `environment`.
    async fn clear_environment_history(&self, environment: Environment) -> CoreResult<()> {
        let ids = self
            .load_history()
            .into_iter()
            .filter(|conversation| conversation.environment == environment)
            .map(|conversation| conversation.id)
            .collect::<Vec<_>>();
        for id in ids {
            self.delete_conversation(&id).await?;
        }
        Ok(())
    }
}

/// Returns the keyring key used for the default AI API key.
pub fn ai_api_key() -> SecretKey {
    SecretKey::for_ai()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_config_default_matches_expected_values() {
        let config = AiConfig::default();
        assert_eq!(config.endpoint_url, "https://api.openai.com/v1");
        assert_eq!(config.model, "gpt-4o-mini");
        assert!(!config.enabled);
        assert_eq!(config.tool_calling, ToolCallingSupport::Unknown);
        assert!(config.never_send_row_values);
        assert!(config.save_history);
    }

    #[test]
    fn ai_config_serde_roundtrip() {
        let config = AiConfig {
            endpoint_url: "http://localhost:11434/v1".to_string(),
            model: "llama3.2".to_string(),
            enabled: true,
            tool_calling: ToolCallingSupport::Native,
            never_send_row_values: true,
            save_history: false,
        };
        let json = serde_json::to_string(&config).unwrap();
        let parsed: AiConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, config);
        assert!(!json.contains("api_key"));
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(value["tool_calling"], "native");
        assert_eq!(value["never_send_row_values"], true);
        assert_eq!(value["save_history"], false);
    }

    #[test]
    fn ai_config_deserializes_with_defaults_for_missing_fields() {
        let parsed: AiConfig = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.endpoint_url, "https://api.openai.com/v1");
        assert_eq!(parsed.model, "gpt-4o-mini");
        assert_eq!(parsed.tool_calling, ToolCallingSupport::Unknown);
        assert!(parsed.never_send_row_values);
        assert!(parsed.save_history);
    }

    #[test]
    fn ai_config_deserializes_legacy_settings_without_new_fields() {
        let legacy = r#"{
            "endpoint_url": "https://gateway.internal/v1",
            "model": "custom-model",
            "enabled": true
        }"#;
        let parsed: AiConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.endpoint_url, "https://gateway.internal/v1");
        assert_eq!(parsed.model, "custom-model");
        assert!(parsed.enabled);
        assert_eq!(parsed.tool_calling, ToolCallingSupport::Unknown);
        assert!(parsed.never_send_row_values);
        assert!(parsed.save_history);
    }

    #[test]
    fn ai_config_deserializes_legacy_settings_file_without_save_history_as_true() {
        let legacy = r#"{
            "endpoint_url": "https://api.openai.com/v1",
            "model": "gpt-4o-mini",
            "enabled": true,
            "tool_calling": "native",
            "never_send_row_values": false
        }"#;
        let parsed: AiConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.tool_calling, ToolCallingSupport::Native);
        assert!(
            !parsed.never_send_row_values,
            "explicit false must remain false for users who opted into row values"
        );
        assert!(
            parsed.save_history,
            "legacy ai_settings.json without save_history must default to true"
        );
    }

    #[test]
    fn secret_key_for_ai_uses_the_dedicated_keyring_entry() {
        let key = SecretKey::for_ai();
        assert_eq!(key.as_str(), "ai:default");
        assert_eq!(key.as_str(), AI_API_KEY_SECRET);
        assert_eq!(ai_api_key(), key);
        assert_ne!(key, SecretKey::for_profile(uuid::Uuid::nil()));
    }

    #[test]
    fn request_and_response_dtos_serde_roundtrip() {
        let request = SqlAssistRequest {
            dialect: Dialect::TSql,
            mode: SqlAssistMode::FixError,
            prompt: "Fix it".to_string(),
            current_sql: Some("SELECT 1".to_string()),
            error_message: Some("boom".to_string()),
            schema_context: vec!["dbo.users".to_string()],
        };
        let json = serde_json::to_string(&request).unwrap();
        let back: SqlAssistRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, request);

        let logs = LogAnalysisRequest {
            source_title: "payments/api".to_string(),
            lines: vec!["ERROR boom".to_string()],
        };
        let json = serde_json::to_string(&logs).unwrap();
        let back: LogAnalysisRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, logs);

        let analysis = LogAnalysisResponse {
            summary: "summary".to_string(),
            root_cause: "cause".to_string(),
            suggested_actions: vec!["act".to_string()],
        };
        let json = serde_json::to_string(&analysis).unwrap();
        let back: LogAnalysisResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, analysis);
    }

    struct NoopAssistant;

    #[async_trait]
    impl AiAssistant for NoopAssistant {
        fn is_configured(&self) -> bool {
            false
        }

        fn config(&self) -> AiConfig {
            AiConfig::default()
        }

        async fn update_config(
            &self,
            _config: AiConfig,
            _new_api_key: Option<String>,
        ) -> CoreResult<()> {
            Ok(())
        }

        async fn assist_sql(
            &self,
            _request: SqlAssistRequest,
            _cancel: CancellationToken,
        ) -> CoreResult<SqlAssistResponse> {
            Err(CoreError::Unsupported("test assistant"))
        }

        async fn analyze_logs(
            &self,
            _request: LogAnalysisRequest,
            _cancel: CancellationToken,
        ) -> CoreResult<LogAnalysisResponse> {
            Err(CoreError::Unsupported("test assistant"))
        }
    }

    #[tokio::test]
    async fn history_methods_have_safe_noop_defaults() {
        use crate::agent::SavedCopilotConversation;
        use crate::profile::Environment;

        let assistant = NoopAssistant;
        assert!(assistant.load_history().is_empty());
        let conversation = SavedCopilotConversation {
            id: "conv-1".to_string(),
            environment: Environment::Dev,
            title: "Title".to_string(),
            updated_at_epoch_ms: 1,
            turns: Vec::new(),
        };
        assert!(assistant.save_conversation(conversation).await.is_ok());
        assert!(assistant.delete_conversation("conv-1").await.is_ok());
        assert!(assistant.clear_history().await.is_ok());
        assert!(
            assistant
                .clear_environment_history(Environment::Dev)
                .await
                .is_ok()
        );
        assert!(assistant.load_history().is_empty());
    }
}
