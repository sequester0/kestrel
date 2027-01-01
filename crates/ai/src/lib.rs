//! OpenAI-compatible AI assistant for Kestrel.
//!
//! The client talks to any OpenAI-compatible `/chat/completions` API (OpenAI, Azure OpenAI, Ollama
//! `/v1`, vLLM, LiteLLM or a corporate gateway). It never logs or persists the API key: the key is
//! resolved from the [`SecretStore`] under [`SecretKey::for_ai`], while only the non-secret
//! [`AiConfig`] is written atomically to `ai_settings.json`.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use directories::ProjectDirs;
use kestrel_core::{
    AgentEvent, AgentOutcome, AgentRequest, AiAssistant, AiConfig, CoreError, CoreResult, Dialect,
    Environment, LogAnalysisRequest, LogAnalysisResponse, SavedCopilotConversation, SqlAssistMode,
    SqlAssistRequest, SqlAssistResponse, ToolCallingSupport,
};
use kestrel_provider_http::reqwest;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::client::{ChatMessage, ChatTransport, HttpChatClient, build_ai_client};

mod agent;
mod client;
mod history;
mod investigate;
mod policy;
mod redact;
mod render;
mod session;
mod tools;

pub use history::{COPILOT_HISTORY_FILE, CopilotHistoryStore};

/// File name of the non-secret AI settings document in the app config directory.
pub const AI_SETTINGS_FILE: &str = "ai_settings.json";

/// OpenAI-compatible assistant backed by the configured HTTP endpoint.
pub struct OpenAiAssistant {
    /// Settings file path, or `None` when no config directory was available.
    path: Option<PathBuf>,
    /// Cached configuration, protected by the same mutex that serializes writes.
    config: Mutex<AiConfig>,
    secrets: Arc<dyn kestrel_core::SecretStore>,
    client: reqwest::Client,
    history: Arc<CopilotHistoryStore>,
}

impl OpenAiAssistant {
    /// Opens `ai_settings.json` inside the platform configuration directory.
    ///
    /// A missing config directory or an unreadable/corrupt settings file falls back to defaults
    /// and logs a warning, matching the profile store's degraded-mode behaviour.
    pub fn open_default(secrets: Arc<dyn kestrel_core::SecretStore>) -> Self {
        let path = ProjectDirs::from("dev", "kestrel", "kestrel")
            .map(|dirs| dirs.config_dir().join(AI_SETTINGS_FILE));
        if path.is_none() {
            tracing::warn!(
                "configuration directory is unavailable; AI settings will stay in memory"
            );
        }
        Self::new(path, secrets)
    }

    /// Creates an assistant backed by an explicit settings file path.
    pub fn with_path(
        path: impl Into<PathBuf>,
        secrets: Arc<dyn kestrel_core::SecretStore>,
    ) -> Self {
        Self::new(Some(path.into()), secrets)
    }

    fn new(path: Option<PathBuf>, secrets: Arc<dyn kestrel_core::SecretStore>) -> Self {
        let config = match path.as_deref() {
            Some(path) => match read_config_file(path) {
                Ok(config) => config,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        path = %path.display(),
                        "could not read AI settings; using defaults"
                    );
                    AiConfig::default()
                }
            },
            None => AiConfig::default(),
        };
        // Reading the OS keyring can block for seconds and must never happen at startup on the
        // UI thread. Configured state is derived from the non-secret settings document; the
        // secret itself is read lazily, off the UI thread, when a request is made.
        let client = build_ai_client().unwrap_or_else(|err| {
            tracing::warn!(error = %err, "could not build the AI HTTP client; using defaults");
            reqwest::Client::new()
        });
        let history = Arc::new(match path.as_deref().and_then(Path::parent) {
            Some(dir) => CopilotHistoryStore::with_path(dir.join(COPILOT_HISTORY_FILE)),
            None => CopilotHistoryStore::open_default(),
        });
        Self {
            path,
            config: Mutex::new(config),
            secrets,
            client,
            history,
        }
    }

    fn lock_config(&self) -> std::sync::MutexGuard<'_, AiConfig> {
        self.config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_config_file(&self, config: &AiConfig) -> CoreResult<()> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let parent = path.parent().ok_or_else(|| {
            CoreError::Internal(format!(
                "AI settings path has no parent directory: {}",
                path.display()
            ))
        })?;
        std::fs::create_dir_all(parent)?;

        let bytes = serde_json::to_vec_pretty(config)?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(AI_SETTINGS_FILE);
        let tmp_path = path.with_file_name(format!("{file_name}.tmp"));

        let write_result = (|| -> std::io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp_path, path)
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        Ok(())
    }

    fn chat_client(&self, config: &AiConfig) -> HttpChatClient {
        HttpChatClient::new(
            self.client.clone(),
            config.endpoint_url.trim(),
            config.model.trim(),
            self.secrets.clone(),
        )
    }

    fn configured_transport(&self, cancel: &CancellationToken) -> CoreResult<HttpChatClient> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let config = self.config();
        if !config.enabled {
            return Err(CoreError::Provider(
                "AI assistant is disabled. Enable it in AI settings.".to_string(),
            ));
        }
        let endpoint_url = config.endpoint_url.trim();
        let model = config.model.trim();
        if endpoint_url.is_empty() || model.is_empty() {
            return Err(CoreError::Provider(
                "AI endpoint URL and model must be configured.".to_string(),
            ));
        }
        Ok(self.chat_client(&config))
    }

    async fn complete(
        &self,
        messages: &[ChatMessage],
        cancel: CancellationToken,
    ) -> CoreResult<String> {
        let transport = self.configured_transport(&cancel)?;
        let values = messages
            .iter()
            .map(ChatMessage::to_value)
            .collect::<Vec<_>>();
        transport.complete_text(values, cancel).await
    }
}

#[async_trait]
impl AiAssistant for OpenAiAssistant {
    fn is_configured(&self) -> bool {
        let config = self.config();
        config.enabled && !config.endpoint_url.trim().is_empty() && !config.model.trim().is_empty()
    }

    fn config(&self) -> AiConfig {
        self.lock_config().clone()
    }

    async fn update_config(&self, config: AiConfig, new_api_key: Option<String>) -> CoreResult<()> {
        let mut normalized = AiConfig {
            endpoint_url: config.endpoint_url.trim().trim_end_matches('/').to_string(),
            model: config.model.trim().to_string(),
            enabled: config.enabled,
            tool_calling: config.tool_calling,
            never_send_row_values: config.never_send_row_values,
            save_history: config.save_history,
        };
        validate_config(&normalized)?;

        let mut current = self.lock_config();
        if current.endpoint_url != normalized.endpoint_url || current.model != normalized.model {
            normalized.tool_calling = ToolCallingSupport::Unknown;
        }
        if let Some(new_key) = new_api_key {
            let key = new_key.trim();
            if !key.is_empty() {
                self.secrets.set(&kestrel_core::SecretKey::for_ai(), key)?;
            }
        }
        self.write_config_file(&normalized)?;
        *current = normalized;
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
        let messages = sql_assist_messages(&request);
        let content = self.complete(&messages, cancel).await?;
        Ok(parse_sql_assist(request.mode, &content))
    }

    async fn analyze_logs(
        &self,
        request: LogAnalysisRequest,
        cancel: CancellationToken,
    ) -> CoreResult<LogAnalysisResponse> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let messages = log_analysis_messages(&request);
        let content = self.complete(&messages, cancel).await?;
        parse_log_analysis(&content)
    }

    async fn test_tool_calling(&self, cancel: CancellationToken) -> CoreResult<ToolCallingSupport> {
        let transport = self.configured_transport(&cancel)?;
        let support = transport.probe_tool_calling(cancel).await?;
        let mut config = self.lock_config();
        if config.tool_calling != support {
            config.tool_calling = support;
            if let Err(err) = self.write_config_file(&config) {
                tracing::warn!(
                    error = %err,
                    "could not persist the tool calling capability to AI settings"
                );
            }
        }
        Ok(support)
    }

    async fn run_agent(
        &self,
        request: AgentRequest,
        events: mpsc::UnboundedSender<AgentEvent>,
        cancel: CancellationToken,
    ) -> CoreResult<AgentOutcome> {
        let config = self.config();
        let transport = self.configured_transport(&cancel)?;
        let transport: Arc<dyn ChatTransport> = Arc::new(transport);
        agent::run_agent(transport, request, config.tool_calling, events, cancel).await
    }

    fn load_history(&self) -> Vec<SavedCopilotConversation> {
        self.history.load()
    }

    async fn save_conversation(&self, conversation: SavedCopilotConversation) -> CoreResult<()> {
        if !self.config().save_history {
            return Ok(());
        }
        let history = self.history.clone();
        run_history_blocking(move || history.upsert(conversation)).await
    }

    async fn delete_conversation(&self, id: &str) -> CoreResult<()> {
        let history = self.history.clone();
        let id = id.to_string();
        run_history_blocking(move || history.delete(&id)).await
    }

    async fn clear_history(&self) -> CoreResult<()> {
        let history = self.history.clone();
        run_history_blocking(move || history.clear()).await
    }

    async fn clear_environment_history(&self, environment: Environment) -> CoreResult<()> {
        let history = self.history.clone();
        run_history_blocking(move || history.clear_environment(environment)).await
    }
}

async fn run_history_blocking<T, F>(operation: F) -> CoreResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> CoreResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|err| CoreError::Internal(format!("Copilot history task failed: {err}")))?
}

fn validate_config(config: &AiConfig) -> CoreResult<()> {
    if config.endpoint_url.is_empty() {
        return Err(CoreError::Provider(
            "endpoint URL must not be empty".to_string(),
        ));
    }
    if !(config.endpoint_url.starts_with("http://") || config.endpoint_url.starts_with("https://"))
    {
        return Err(CoreError::Provider(
            "endpoint URL must start with http:// or https://".to_string(),
        ));
    }
    if config.model.is_empty() {
        return Err(CoreError::Provider("model must not be empty".to_string()));
    }
    Ok(())
}

fn read_config_file(path: &Path) -> CoreResult<AiConfig> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            if raw.trim().is_empty() {
                return Ok(AiConfig::default());
            }
            Ok(serde_json::from_str(&raw)?)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(AiConfig::default()),
        Err(err) => Err(err.into()),
    }
}

fn dialect_label(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => "PostgreSQL",
        Dialect::TSql => "Microsoft SQL Server (T-SQL)",
        Dialect::MySql => "MySQL / MariaDB",
        Dialect::ClickHouse => "ClickHouse",
    }
}

fn sql_assist_messages(request: &SqlAssistRequest) -> Vec<ChatMessage> {
    let dialect = dialect_label(request.dialect);
    let system = format!(
        "You are Kestrel's SQL assistant. Produce safe, idiomatic {dialect} SQL. \
         When generating or fixing SQL, return the complete statement in a single fenced \
         ```sql code block followed by a short explanation. When explaining SQL, respond with a \
         concise explanation and do not generate a new query. Never invent tables that are not \
         present in the provided schema context when tables are listed."
    );

    let schema = if request.schema_context.is_empty() {
        "(no schema metadata loaded)".to_string()
    } else {
        request
            .schema_context
            .iter()
            .map(|table| format!("- {table}"))
            .collect::<Vec<_>>()
            .join("\n")
    };

    let user = match request.mode {
        SqlAssistMode::Generate => {
            let mut text = format!(
                "Dialect: {dialect}\nTask: Generate SQL for the following request.\nRequest: {}\nLoaded tables:\n{schema}",
                request.prompt.trim()
            );
            if let Some(current_sql) = request
                .current_sql
                .as_deref()
                .map(str::trim)
                .filter(|sql| !sql.is_empty())
            {
                text.push_str(&format!(
                    "\nCurrent editor SQL (reference only):\n```sql\n{current_sql}\n```"
                ));
            }
            text
        }
        SqlAssistMode::FixError => {
            let current_sql = request
                .current_sql
                .as_deref()
                .map(str::trim)
                .filter(|sql| !sql.is_empty())
                .unwrap_or("(no SQL provided)");
            let error = request
                .error_message
                .as_deref()
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .unwrap_or("(no error message provided)");
            format!(
                "Dialect: {dialect}\nTask: Fix the SQL statement that failed.\nGoal: {}\nCurrent SQL:\n```sql\n{current_sql}\n```\nError message:\n{error}\nLoaded tables:\n{schema}",
                request.prompt.trim()
            )
        }
        SqlAssistMode::Explain => {
            let current_sql = request
                .current_sql
                .as_deref()
                .map(str::trim)
                .filter(|sql| !sql.is_empty())
                .unwrap_or("(no SQL provided)");
            format!(
                "Dialect: {dialect}\nTask: Explain the following SQL statement.\nQuestion: {}\nSQL:\n```sql\n{current_sql}\n```\nLoaded tables:\n{schema}",
                request.prompt.trim()
            )
        }
    };

    vec![ChatMessage::system(system), ChatMessage::user(user)]
}

fn log_analysis_messages(request: &LogAnalysisRequest) -> Vec<ChatMessage> {
    let system =
        "You are Kestrel's site reliability log analysis assistant. Perform a concise root \
        cause analysis of the provided log lines. Respond ONLY with a valid JSON object of the \
        form {\"summary\": \"...\", \"root_cause\": \"...\", \"suggested_actions\": [\"...\"]}. \
        Do not include Markdown fences or any prose outside the JSON object."
            .to_string();
    let lines = if request.lines.is_empty() {
        "(no log lines provided)".to_string()
    } else {
        request.lines.join("\n")
    };
    let user = format!(
        "Log source: {}\nLog lines ({}):\n```\n{}\n```",
        request.source_title.trim(),
        request.lines.len(),
        lines
    );
    vec![ChatMessage::system(system), ChatMessage::user(user)]
}

/// A fenced block found in a model response.
struct FenceScan {
    blocks: Vec<(String, String)>,
    outside: String,
}

fn scan_fences(content: &str) -> FenceScan {
    let mut blocks = Vec::new();
    let mut outside_lines = Vec::new();
    let mut lines = content.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            let language = rest.trim().to_ascii_lowercase();
            let mut code_lines = Vec::new();
            for inner in lines.by_ref() {
                if inner.trim_start().starts_with("```") {
                    break;
                }
                code_lines.push(inner);
            }
            blocks.push((language, code_lines.join("\n")));
        } else {
            outside_lines.push(line);
        }
    }
    FenceScan {
        blocks,
        outside: outside_lines.join("\n").trim().to_string(),
    }
}

fn is_sql_language(language: &str) -> bool {
    language.contains("sql")
        || matches!(
            language,
            "postgres" | "postgresql" | "pgsql" | "tsql" | "plpgsql" | "mssql" | "mysql" | "sqlite"
        )
}

fn select_sql_block(scan: &FenceScan) -> Option<String> {
    let selected = scan
        .blocks
        .iter()
        .find(|(language, _)| is_sql_language(language))
        .or_else(|| scan.blocks.first())?;
    let code = selected.1.trim();
    (!code.is_empty()).then(|| code.to_string())
}

fn looks_like_sql(text: &str) -> bool {
    let first_word = text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_start_matches('(')
        .to_ascii_uppercase();
    matches!(
        first_word.as_str(),
        "SELECT"
            | "WITH"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "MERGE"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TRUNCATE"
            | "EXPLAIN"
            | "VALUES"
            | "TABLE"
            | "SHOW"
            | "DECLARE"
            | "SET"
            | "CALL"
            | "GRANT"
            | "REVOKE"
    )
}

fn parse_sql_assist(mode: SqlAssistMode, content: &str) -> SqlAssistResponse {
    let trimmed = content.trim();
    let scan = scan_fences(trimmed);
    match mode {
        SqlAssistMode::Explain => {
            let explanation = if !scan.outside.is_empty() {
                scan.outside
            } else if scan.blocks.is_empty() {
                trimmed.to_string()
            } else {
                scan.blocks
                    .iter()
                    .map(|(_, code)| code.trim())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            };
            SqlAssistResponse {
                sql: None,
                explanation,
            }
        }
        SqlAssistMode::Generate | SqlAssistMode::FixError => {
            if let Some(sql) = select_sql_block(&scan) {
                SqlAssistResponse {
                    sql: Some(sql),
                    explanation: scan.outside,
                }
            } else if scan.blocks.is_empty() && looks_like_sql(trimmed) {
                SqlAssistResponse {
                    sql: Some(trimmed.to_string()),
                    explanation: String::new(),
                }
            } else {
                SqlAssistResponse {
                    sql: None,
                    explanation: trimmed.to_string(),
                }
            }
        }
    }
}

fn parse_log_analysis(content: &str) -> CoreResult<LogAnalysisResponse> {
    let trimmed = content.trim();
    let scan = scan_fences(trimmed);
    let candidate_source = scan
        .blocks
        .iter()
        .find(|(language, _)| language.is_empty() || language.contains("json"))
        .map(|(_, code)| code.trim())
        .unwrap_or(trimmed);
    let json_slice = extract_json_object(candidate_source).unwrap_or(candidate_source);
    let mut response: LogAnalysisResponse = serde_json::from_str(json_slice).map_err(|err| {
        CoreError::Provider(format!(
            "AI returned an invalid log analysis response: {err} ({})",
            client::body_snippet(candidate_source)
        ))
    })?;
    response.summary = response.summary.trim().to_string();
    response.root_cause = response.root_cause.trim().to_string();
    response.suggested_actions = response
        .suggested_actions
        .into_iter()
        .map(|action| action.trim().to_string())
        .filter(|action| !action.is_empty())
        .collect();
    Ok(response)
}

fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end >= start).then(|| &text[start..=end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{
        AI_API_KEY_SECRET, ChatRole, Environment, InMemorySecretStore, SavedCopilotTurn, SecretKey,
        SecretStore,
    };

    fn sql_request(mode: SqlAssistMode) -> SqlAssistRequest {
        SqlAssistRequest {
            dialect: Dialect::Postgres,
            mode,
            prompt: "Show the top players".to_string(),
            current_sql: Some("SELECT * FROM charcters".to_string()),
            error_message: Some("relation \"charcters\" does not exist".to_string()),
            schema_context: vec![
                "public.characters".to_string(),
                "public.audit_logs".to_string(),
            ],
        }
    }

    fn log_request() -> LogAnalysisRequest {
        LogAnalysisRequest {
            source_title: "payments/api-7d9f8c-x2k9p".to_string(),
            lines: vec![
                "WARN upstream latency above budget provider=stripe".to_string(),
                "ERROR failed to capture charge reason=\"upstream timeout after 30s\"".to_string(),
            ],
        }
    }

    #[test]
    fn generate_prompt_includes_task_schema_dialect_and_reference_sql() {
        let request = sql_request(SqlAssistMode::Generate);
        let messages = sql_assist_messages(&request);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert!(messages[0].content.contains("PostgreSQL"));
        assert_eq!(messages[1].role, "user");
        let user = &messages[1].content;
        assert!(user.contains("Generate SQL"));
        assert!(user.contains("Show the top players"));
        assert!(user.contains("PostgreSQL"));
        assert!(user.contains("public.characters"));
        assert!(user.contains("public.audit_logs"));
        assert!(user.contains("SELECT * FROM charcters"));
    }

    #[test]
    fn fix_prompt_includes_error_message_and_tsql_dialect() {
        let mut request = sql_request(SqlAssistMode::FixError);
        request.dialect = Dialect::TSql;
        let messages = sql_assist_messages(&request);
        assert!(messages[0].content.contains("Microsoft SQL Server"));
        let user = &messages[1].content;
        assert!(user.contains("Fix the SQL statement"));
        assert!(user.contains("Show the top players"));
        assert!(user.contains("SELECT * FROM charcters"));
        assert!(user.contains("relation \"charcters\" does not exist"));
        assert!(user.contains("Microsoft SQL Server (T-SQL)"));
        assert!(user.contains("public.characters"));
    }

    #[test]
    fn explain_prompt_includes_sql_and_question() {
        let request = sql_request(SqlAssistMode::Explain);
        let messages = sql_assist_messages(&request);
        let user = &messages[1].content;
        assert!(user.contains("Explain the following SQL statement"));
        assert!(user.contains("Show the top players"));
        assert!(user.contains("SELECT * FROM charcters"));
        assert!(user.contains("public.audit_logs"));
    }

    #[test]
    fn log_prompt_includes_source_title_and_all_lines() {
        let request = log_request();
        let messages = log_analysis_messages(&request);
        assert_eq!(messages.len(), 2);
        assert!(messages[0].content.contains("JSON"));
        assert!(messages[0].content.contains("root_cause"));
        let user = &messages[1].content;
        assert!(user.contains("payments/api-7d9f8c-x2k9p"));
        assert!(user.contains("upstream latency above budget"));
        assert!(user.contains("upstream timeout after 30s"));
        assert!(user.contains("Log lines (2)"));
    }

    #[test]
    fn extracts_fenced_sql_and_explanation() {
        let content = "Here is the query:\n```sql\nSELECT name, score\nFROM public.characters\nORDER BY score DESC;\n```\nIt lists the highest scores first.";
        let response = parse_sql_assist(SqlAssistMode::Generate, content);
        assert_eq!(
            response.sql.as_deref(),
            Some("SELECT name, score\nFROM public.characters\nORDER BY score DESC;")
        );
        assert!(response.explanation.contains("Here is the query:"));
        assert!(response.explanation.contains("highest scores first"));
        assert!(!response.explanation.contains("SELECT name"));
    }

    #[test]
    fn prefers_sql_labelled_fence_and_handles_unlabelled_fences() {
        let mixed = "Example:\n```\nnot sql\n```\nAnswer:\n```SQL\nSELECT 1;\n```\nDone.";
        let response = parse_sql_assist(SqlAssistMode::Generate, mixed);
        assert_eq!(response.sql.as_deref(), Some("SELECT 1;"));
        assert!(response.explanation.contains("Example:"));
        assert!(response.explanation.contains("Done."));

        let plain = "```\nUPDATE t SET x = 1;\n```";
        let response = parse_sql_assist(SqlAssistMode::FixError, plain);
        assert_eq!(response.sql.as_deref(), Some("UPDATE t SET x = 1;"));
        assert_eq!(response.explanation, "");
    }

    #[test]
    fn handles_unclosed_fence_and_raw_sql_without_fence() {
        let unclosed = "```sql\nSELECT 42;\n";
        let response = parse_sql_assist(SqlAssistMode::Generate, unclosed);
        assert_eq!(response.sql.as_deref(), Some("SELECT 42;"));

        let raw = "  select id from users;  ";
        let response = parse_sql_assist(SqlAssistMode::FixError, raw);
        assert_eq!(response.sql.as_deref(), Some("select id from users;"));
        assert_eq!(response.explanation, "");
    }

    #[test]
    fn non_sql_prose_response_has_no_sql() {
        let response = parse_sql_assist(
            SqlAssistMode::Generate,
            "I cannot generate that query without more context.",
        );
        assert_eq!(response.sql, None);
        assert!(response.explanation.contains("without more context"));
    }

    #[test]
    fn explain_mode_never_returns_sql() {
        let content = "```sql\nSELECT 1;\n```\nThis query returns the constant 1.";
        let response = parse_sql_assist(SqlAssistMode::Explain, content);
        assert_eq!(response.sql, None);
        assert_eq!(response.explanation, "This query returns the constant 1.");

        let plain = "It selects every row from the table.";
        let response = parse_sql_assist(SqlAssistMode::Explain, plain);
        assert_eq!(response.sql, None);
        assert_eq!(response.explanation, plain);
    }

    #[test]
    fn parses_plain_and_fenced_log_analysis_json() {
        let plain = r#"{
            "summary": " Stripe timeouts ",
            "root_cause": " Upstream Stripe authorize calls exceed 30s. ",
            "suggested_actions": [" Check Stripe status ", "", " Add a circuit breaker "]
        }"#;
        let parsed = parse_log_analysis(plain).unwrap();
        assert_eq!(parsed.summary, "Stripe timeouts");
        assert_eq!(
            parsed.root_cause,
            "Upstream Stripe authorize calls exceed 30s."
        );
        assert_eq!(
            parsed.suggested_actions,
            vec!["Check Stripe status", "Add a circuit breaker"]
        );

        let fenced = format!("```json\n{plain}\n```");
        assert_eq!(parse_log_analysis(&fenced).unwrap(), parsed);

        let prefixed = format!("Here is the analysis:\n{plain}\nThanks.");
        assert_eq!(parse_log_analysis(&prefixed).unwrap(), parsed);
    }

    #[test]
    fn invalid_log_analysis_is_rejected() {
        assert!(matches!(
            parse_log_analysis("not json at all"),
            Err(CoreError::Provider(_))
        ));
        assert!(matches!(
            parse_log_analysis(r#"{"summary":"only summary"}"#),
            Ok(response) if response.summary == "only summary" && response.root_cause.is_empty()
        ));
    }

    #[tokio::test]
    async fn update_config_persists_non_secret_config_and_keyring_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let secrets = Arc::new(InMemorySecretStore::new());
        let assistant = OpenAiAssistant::with_path(&path, secrets.clone());

        assert_eq!(assistant.config(), AiConfig::default());
        assert!(!assistant.is_configured());

        let config = AiConfig {
            endpoint_url: "https://api.openai.com/v1/".to_string(),
            model: "  gpt-4o  ".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        assistant
            .update_config(config, Some("  sk-super-secret  ".to_string()))
            .await
            .unwrap();

        let saved = assistant.config();
        assert_eq!(saved.endpoint_url, "https://api.openai.com/v1");
        assert_eq!(saved.model, "gpt-4o");
        assert!(saved.enabled);
        assert_eq!(saved.tool_calling, ToolCallingSupport::Unknown);
        assert!(assistant.is_configured());

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("sk-super-secret"),
            "API key must never be written to ai_settings.json"
        );
        let on_disk: AiConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(on_disk, saved);

        assert_eq!(
            secrets.get(&SecretKey::for_ai()).unwrap().as_deref(),
            Some("sk-super-secret")
        );
        assert_eq!(AI_API_KEY_SECRET, "ai:default");

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![AI_SETTINGS_FILE.to_string()]);

        // Reload from disk: non-secret config and key presence come back.
        let reloaded = OpenAiAssistant::with_path(&path, secrets.clone());
        assert_eq!(reloaded.config(), saved);
        assert!(reloaded.is_configured());
    }

    #[tokio::test]
    async fn update_config_resets_tool_calling_only_when_endpoint_or_model_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let secrets = Arc::new(InMemorySecretStore::new());
        let assistant = OpenAiAssistant::with_path(&path, secrets);

        let base = AiConfig {
            endpoint_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            enabled: true,
            tool_calling: ToolCallingSupport::Native,
            never_send_row_values: true,
            save_history: true,
        };
        assistant.update_config(base, None).await.unwrap();
        let saved = assistant.config();
        assert_eq!(saved.tool_calling, ToolCallingSupport::Native);
        assert!(saved.never_send_row_values);

        // Same endpoint and model keeps the probed capability.
        assistant.update_config(saved.clone(), None).await.unwrap();
        assert_eq!(assistant.config().tool_calling, ToolCallingSupport::Native);

        let changed_model = AiConfig {
            model: "gpt-4o".to_string(),
            tool_calling: ToolCallingSupport::Native,
            ..saved.clone()
        };
        assistant.update_config(changed_model, None).await.unwrap();
        let after_model = assistant.config();
        assert_eq!(after_model.tool_calling, ToolCallingSupport::Unknown);
        assert!(after_model.never_send_row_values);

        let changed_endpoint = AiConfig {
            endpoint_url: "https://gateway.internal/v1".to_string(),
            tool_calling: ToolCallingSupport::Native,
            ..after_model
        };
        assistant
            .update_config(changed_endpoint, None)
            .await
            .unwrap();
        assert_eq!(assistant.config().tool_calling, ToolCallingSupport::Unknown);
    }

    #[tokio::test]
    async fn blank_api_key_keeps_the_existing_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let secrets = Arc::new(InMemorySecretStore::new());
        let assistant = OpenAiAssistant::with_path(&path, secrets.clone());

        let config = AiConfig {
            endpoint_url: "http://localhost:11434/v1".to_string(),
            model: "llama3".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        assistant
            .update_config(config.clone(), Some("sk-existing".to_string()))
            .await
            .unwrap();
        assistant.update_config(config.clone(), None).await.unwrap();
        assistant
            .update_config(config.clone(), Some("   ".to_string()))
            .await
            .unwrap();

        assert_eq!(
            secrets.get(&SecretKey::for_ai()).unwrap().as_deref(),
            Some("sk-existing")
        );
        assert!(assistant.is_configured());
    }

    #[tokio::test]
    async fn local_keyless_endpoint_is_configured_without_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let secrets = Arc::new(InMemorySecretStore::new());
        let assistant = OpenAiAssistant::with_path(&path, secrets);

        let disabled = AiConfig {
            endpoint_url: "http://localhost:11434/v1".to_string(),
            model: "llama3".to_string(),
            enabled: false,
            ..AiConfig::default()
        };
        assistant.update_config(disabled, None).await.unwrap();
        assert!(!assistant.is_configured());

        let enabled = AiConfig {
            enabled: true,
            ..assistant.config()
        };
        assistant.update_config(enabled, None).await.unwrap();
        assert!(assistant.is_configured());
    }

    #[tokio::test]
    async fn update_config_rejects_invalid_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let secrets = Arc::new(InMemorySecretStore::new());
        let assistant = OpenAiAssistant::with_path(&path, secrets);

        let empty_endpoint = AiConfig {
            endpoint_url: "   ".to_string(),
            model: "gpt-4o-mini".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        assert!(assistant.update_config(empty_endpoint, None).await.is_err());

        let bad_scheme = AiConfig {
            endpoint_url: "ftp://example.test/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        assert!(assistant.update_config(bad_scheme, None).await.is_err());

        let empty_model = AiConfig {
            endpoint_url: "https://api.openai.com/v1".to_string(),
            model: "  ".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        assert!(assistant.update_config(empty_model, None).await.is_err());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn corrupt_config_file_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        std::fs::write(&path, "{ not json").unwrap();
        let assistant = OpenAiAssistant::with_path(&path, Arc::new(InMemorySecretStore::new()));
        assert_eq!(assistant.config(), AiConfig::default());
    }

    #[test]
    fn opening_config_does_not_read_the_secret_store() {
        struct PanicSecrets;
        impl SecretStore for PanicSecrets {
            fn set(&self, _: &SecretKey, _: &str) -> CoreResult<()> {
                panic!("startup must not write to the secret store");
            }

            fn get(&self, _: &SecretKey) -> CoreResult<Option<String>> {
                panic!("startup must not read from the secret store");
            }

            fn delete(&self, _: &SecretKey) -> CoreResult<()> {
                panic!("startup must not delete secrets");
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let config = AiConfig {
            endpoint_url: "https://api.openai.com/v1".to_string(),
            model: "gpt-4o-mini".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();

        let assistant = OpenAiAssistant::with_path(&path, Arc::new(PanicSecrets));
        assert_eq!(assistant.config(), config);
        assert!(assistant.is_configured());
    }

    #[tokio::test]
    async fn cancelled_requests_return_cancelled_before_any_network_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let assistant = OpenAiAssistant::with_path(&path, Arc::new(InMemorySecretStore::new()));
        let cancel = CancellationToken::new();
        cancel.cancel();

        let sql = assistant
            .assist_sql(sql_request(SqlAssistMode::Generate), cancel.clone())
            .await;
        assert!(matches!(sql, Err(CoreError::Cancelled)));

        let logs = assistant.analyze_logs(log_request(), cancel.clone()).await;
        assert!(matches!(logs, Err(CoreError::Cancelled)));

        let probe = assistant.test_tool_calling(cancel).await;
        assert!(matches!(probe, Err(CoreError::Cancelled)));
    }

    #[tokio::test]
    async fn disabled_assistant_rejects_tool_probe_before_network() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let assistant = OpenAiAssistant::with_path(&path, Arc::new(InMemorySecretStore::new()));
        let result = assistant.test_tool_calling(CancellationToken::new()).await;
        assert!(matches!(result, Err(CoreError::Provider(_))));
    }

    fn saved_conversation(id: &str, environment: Environment) -> SavedCopilotConversation {
        SavedCopilotConversation {
            id: id.to_string(),
            environment,
            title: "Investigate queues".to_string(),
            updated_at_epoch_ms: 1_725_000_000_000,
            turns: vec![
                SavedCopilotTurn {
                    role: ChatRole::User,
                    text: "Why is the queue backing up?".to_string(),
                    tool_summaries: Vec::new(),
                },
                SavedCopilotTurn {
                    role: ChatRole::Assistant,
                    text: "Consumers are disconnected [E1].".to_string(),
                    tool_summaries: vec!["[E1] queue_list: queues (12 ms)".to_string()],
                },
            ],
        }
    }

    #[tokio::test]
    async fn history_round_trips_and_is_isolated_to_the_explicit_settings_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let secrets = Arc::new(InMemorySecretStore::new());
        let assistant = OpenAiAssistant::with_path(&path, secrets.clone());

        assert!(assistant.load_history().is_empty());
        let dev = saved_conversation("conv-dev", Environment::Dev);
        let mut test = saved_conversation("conv-test", Environment::Test);
        test.updated_at_epoch_ms += 1;
        assistant.save_conversation(dev.clone()).await.unwrap();
        assistant.save_conversation(test.clone()).await.unwrap();

        let history_path = dir.path().join(COPILOT_HISTORY_FILE);
        assert!(history_path.exists());
        assert!(
            !path
                .parent()
                .unwrap()
                .join("copilot_history.json.tmp")
                .exists()
        );
        assert_eq!(assistant.load_history(), vec![test.clone(), dev.clone()]);

        let reloaded = OpenAiAssistant::with_path(&path, secrets);
        assert_eq!(reloaded.load_history(), vec![test.clone(), dev.clone()]);

        reloaded.delete_conversation("conv-dev").await.unwrap();
        assert_eq!(reloaded.load_history(), vec![test.clone()]);

        reloaded.clear_history().await.unwrap();
        assert!(reloaded.load_history().is_empty());
        assert_eq!(std::fs::read_to_string(&history_path).unwrap().trim(), "[]");
    }

    #[tokio::test]
    async fn save_conversation_is_skipped_when_save_history_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(AI_SETTINGS_FILE);
        let secrets = Arc::new(InMemorySecretStore::new());
        let assistant = OpenAiAssistant::with_path(&path, secrets);

        let disabled = AiConfig {
            save_history: false,
            ..AiConfig::default()
        };
        assistant.update_config(disabled, None).await.unwrap();
        assistant
            .save_conversation(saved_conversation("conv-skip", Environment::Dev))
            .await
            .unwrap();
        assert!(assistant.load_history().is_empty());
        assert!(!dir.path().join(COPILOT_HISTORY_FILE).exists());

        let enabled = AiConfig {
            save_history: true,
            ..assistant.config()
        };
        assistant.update_config(enabled, None).await.unwrap();
        assistant
            .save_conversation(saved_conversation("conv-save", Environment::Dev))
            .await
            .unwrap();
        let loaded = assistant.load_history();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "conv-save");
        assert!(dir.path().join(COPILOT_HISTORY_FILE).exists());
    }
}
