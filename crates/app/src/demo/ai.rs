//! Offline demo AI assistant used by `KESTREL_DEMO=1`.
//!
//! The demo assistant is deterministic and instant, so SQL generation/fix and log root cause
//! analysis can be inspected without an API key or network access.

use std::sync::Mutex;

use async_trait::async_trait;
use kestrel_core::{
    AiAssistant, AiConfig, CancellationToken, CoreError, CoreResult, LogAnalysisRequest,
    LogAnalysisResponse, SqlAssistMode, SqlAssistRequest, SqlAssistResponse,
};

/// Deterministic in-process AI assistant for demo mode.
pub struct DemoAiAssistant {
    config: Mutex<AiConfig>,
}

impl DemoAiAssistant {
    /// Creates an enabled demo assistant with a realistic-looking placeholder endpoint.
    pub fn new() -> Self {
        let config = AiConfig {
            endpoint_url: "https://demo.kestrel.local/v1".to_string(),
            model: "kestrel-demo".to_string(),
            enabled: true,
            ..AiConfig::default()
        };
        Self {
            config: Mutex::new(config),
        }
    }

    fn lock_config(&self) -> std::sync::MutexGuard<'_, AiConfig> {
        self.config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for DemoAiAssistant {
    fn default() -> Self {
        Self::new()
    }
}

fn demo_table(request: &SqlAssistRequest) -> String {
    request
        .schema_context
        .iter()
        .find(|table| table.contains("characters"))
        .cloned()
        .or_else(|| request.schema_context.first().cloned())
        .unwrap_or_else(|| "public.characters".to_string())
}

fn demo_generate(request: &SqlAssistRequest) -> SqlAssistResponse {
    let table = demo_table(request);
    let prompt = request.prompt.to_ascii_lowercase();
    let sql = if prompt.contains("score")
        || prompt.contains("top")
        || prompt.contains("leaderboard")
        || prompt.contains("highest")
        || prompt.contains("rank")
    {
        format!(
            "SELECT id, name, class, level, score\nFROM {table}\nORDER BY score DESC\nLIMIT 10;"
        )
    } else if prompt.contains("count") || prompt.contains("how many") {
        format!("SELECT COUNT(*) AS character_count\nFROM {table};")
    } else if prompt.contains("class") || prompt.contains("group") {
        format!(
            "SELECT class, COUNT(*) AS players, AVG(level)::numeric(10, 2) AS avg_level\nFROM {table}\nGROUP BY class\nORDER BY players DESC;"
        )
    } else {
        format!(
            "SELECT id, name, class, level, score\nFROM {table}\nORDER BY level DESC\nLIMIT 20;"
        )
    };
    SqlAssistResponse {
        sql: Some(sql),
        explanation: format!(
            "Demo AI generated an idempotent, read-only query over `{table}` from your prompt."
        ),
    }
}

fn demo_fix(request: &SqlAssistRequest) -> SqlAssistResponse {
    let current = request.current_sql.as_deref().unwrap_or_default();
    let mut fixed = current.trim().to_string();
    if fixed.is_empty() {
        fixed = "SELECT id, name, score FROM public.characters LIMIT 100;".to_string();
    } else {
        if fixed.contains("charcters") {
            fixed = fixed.replace("charcters", "characters");
        }
        if fixed.contains("players_accounts") {
            fixed = fixed.replace("players_accounts", "player_accounts");
        }
        // A trailing WHERE clause is a common incomplete-editor mistake; finish it sensibly.
        let trimmed = fixed.trim_end().trim_end_matches(';').trim_end();
        if trimmed.to_ascii_uppercase().ends_with("WHERE") {
            fixed = format!("{trimmed} level > 0;");
        } else if !fixed.trim_end().ends_with(';') {
            fixed.push(';');
        }
    }
    let reason = request
        .error_message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .unwrap_or("the previous SQL error");
    SqlAssistResponse {
        sql: Some(fixed),
        explanation: format!(
            "Demo AI corrected the identifier/clause issue reported by `{reason}` and kept the statement read-only."
        ),
    }
}

fn demo_explain(request: &SqlAssistRequest) -> SqlAssistResponse {
    let current = request
        .current_sql
        .as_deref()
        .map(str::trim)
        .filter(|sql| !sql.is_empty())
        .unwrap_or("(no SQL provided)");
    let lower = current.to_ascii_lowercase();
    let explanation = if lower.contains("characters") {
        let mut text = String::from(
            "This query reads from the `characters` table. It selects the requested columns and returns a bounded result set",
        );
        if lower.contains("order by score desc") {
            text.push_str(", sorting the highest scores first");
        } else if lower.contains("order by") {
            text.push_str(" in the requested order");
        }
        if lower.contains("limit") {
            text.push_str(" with a LIMIT applied to keep the preview small");
        }
        text.push_str(". It does not modify any data.");
        text
    } else if lower.contains("select") {
        format!(
            "This is a read-only SELECT statement. It reads data from the referenced relation(s) without modifying rows; review the WHERE and ORDER BY clauses for filtering and ordering behavior.\n\nSQL: {current}"
        )
    } else {
        format!("Demo AI reviewed the statement `{current}` and found no obvious syntax issue.")
    };
    SqlAssistResponse {
        sql: None,
        explanation,
    }
}

fn payment_analysis(request: &LogAnalysisRequest) -> LogAnalysisResponse {
    LogAnalysisResponse {
        summary: format!(
            "`{}` shows Stripe upstream authorization timeouts and failed charge captures, mixed with background sync retries.",
            request.source_title
        ),
        root_cause: "Calls to Stripe `authorize` exceed the 400ms latency budget and hit an upstream timeout after 30s, so the payment API fails to capture charges; DNS failures in the background sync add retry/backoff noise.".to_string(),
        suggested_actions: vec![
            "Check the Stripe status page and account rate limits for upstream latency or degradation.".to_string(),
            "Inspect the Stripe authorize latency dashboard and trace the slowest failed `charge_id` requests.".to_string(),
            "Verify cluster egress DNS resolution and tune background sync retry backoff to avoid retry storms.".to_string(),
            "Add a circuit breaker or queue failed captures for idempotent replay instead of failing requests inline.".to_string(),
        ],
    }
}

fn generic_analysis(request: &LogAnalysisRequest) -> LogAnalysisResponse {
    let first_error = request
        .lines
        .iter()
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("error") || lower.contains("panic") || lower.contains("timeout")
        })
        .cloned();
    let root_cause = match &first_error {
        Some(line) => format!("The first failing log line is: {}", line.trim()),
        None => "No explicit error signature was found in the selected log lines; the issue may be performance-related or outside this window.".to_string(),
    };
    LogAnalysisResponse {
        summary: format!(
            "Analyzed {} log lines from `{}`.",
            request.lines.len(),
            request.source_title
        ),
        root_cause,
        suggested_actions: vec![
            "Inspect the full logs around the first error or warning for the failing component.".to_string(),
            "Check upstream dependencies and recent deployments for changes near the failure time.".to_string(),
            "Verify resource limits, retry settings and network connectivity for the affected service.".to_string(),
        ],
    }
}

#[async_trait]
impl AiAssistant for DemoAiAssistant {
    fn is_configured(&self) -> bool {
        let config = self.lock_config();
        config.enabled && !config.endpoint_url.trim().is_empty() && !config.model.trim().is_empty()
    }

    fn config(&self) -> AiConfig {
        self.lock_config().clone()
    }

    async fn update_config(
        &self,
        config: AiConfig,
        _new_api_key: Option<String>,
    ) -> CoreResult<()> {
        *self.lock_config() = AiConfig {
            endpoint_url: config.endpoint_url.trim().trim_end_matches('/').to_string(),
            model: config.model.trim().to_string(),
            enabled: config.enabled,
            ..config
        };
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
        Ok(match request.mode {
            SqlAssistMode::Generate => demo_generate(&request),
            SqlAssistMode::FixError => demo_fix(&request),
            SqlAssistMode::Explain => demo_explain(&request),
        })
    }

    async fn analyze_logs(
        &self,
        request: LogAnalysisRequest,
        cancel: CancellationToken,
    ) -> CoreResult<LogAnalysisResponse> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let haystack = format!(
            "{} {}",
            request.source_title.to_ascii_lowercase(),
            request.lines.join("\n").to_ascii_lowercase()
        );
        let payments = haystack.contains("payments")
            || haystack.contains("payments/api")
            || haystack.contains("api-7d9f8c")
            || haystack.contains("stripe");
        Ok(if payments {
            payment_analysis(&request)
        } else {
            generic_analysis(&request)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kestrel_core::{Dialect, SqlAssistRequest};

    fn request(mode: SqlAssistMode, prompt: &str) -> SqlAssistRequest {
        SqlAssistRequest {
            dialect: Dialect::Postgres,
            mode,
            prompt: prompt.to_string(),
            current_sql: Some("SELECT * FROM charcters WHERE".to_string()),
            error_message: Some("relation \"charcters\" does not exist".to_string()),
            schema_context: vec!["public.characters".to_string()],
        }
    }

    #[tokio::test]
    async fn demo_is_configured_and_generates_sql() {
        let ai = DemoAiAssistant::new();
        assert!(ai.is_configured());
        assert!(ai.config().enabled);

        let response = ai
            .assist_sql(
                request(SqlAssistMode::Generate, "top scores"),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let sql = response.sql.expect("generated SQL");
        assert!(sql.contains("FROM public.characters"));
        assert!(sql.to_ascii_lowercase().contains("order by score desc"));
        assert!(sql.to_ascii_lowercase().contains("limit"));
        assert!(!response.explanation.is_empty());
    }

    #[tokio::test]
    async fn demo_fixes_a_typo_and_explains_sql() {
        let ai = DemoAiAssistant::new();
        let fixed = ai
            .assist_sql(
                request(SqlAssistMode::FixError, ""),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let sql = fixed.sql.expect("fixed SQL");
        assert!(sql.contains("characters"));
        assert!(!sql.contains("charcters"));
        assert!(sql.ends_with(';'));

        let explained = ai
            .assist_sql(
                request(SqlAssistMode::Explain, ""),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(explained.sql.is_none());
        assert!(!explained.explanation.is_empty());
    }

    #[tokio::test]
    async fn demo_analyzes_payments_api_logs_with_structured_root_cause() {
        let ai = DemoAiAssistant::new();
        let analysis = ai
            .analyze_logs(
                LogAnalysisRequest {
                    source_title: "payments/api-7d9f8c-x2k9p".to_string(),
                    lines: vec![
                        "WARN  upstream latency above budget provider=stripe".to_string(),
                        "ERROR failed to capture charge reason=\"upstream timeout after 30s\""
                            .to_string(),
                    ],
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(analysis.summary.contains("payments/api-7d9f8c-x2k9p"));
        assert!(analysis.root_cause.to_ascii_lowercase().contains("stripe"));
        assert!(analysis.root_cause.to_ascii_lowercase().contains("timeout"));
        assert!(!analysis.suggested_actions.is_empty());
    }

    #[tokio::test]
    async fn demo_analysis_falls_back_for_other_sources_and_honors_cancel() {
        let ai = DemoAiAssistant::new();
        let analysis = ai
            .analyze_logs(
                LogAnalysisRequest {
                    source_title: "ci/build".to_string(),
                    lines: vec!["ERROR compile failed".to_string()],
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(analysis.root_cause.contains("ERROR compile failed"));

        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(matches!(
            ai.analyze_logs(
                LogAnalysisRequest {
                    source_title: "x".to_string(),
                    lines: vec![],
                },
                cancel.clone(),
            )
            .await,
            Err(CoreError::Cancelled)
        ));
        assert!(matches!(
            ai.assist_sql(request(SqlAssistMode::Generate, "x"), cancel)
                .await,
            Err(CoreError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn demo_config_can_be_disabled() {
        let ai = DemoAiAssistant::new();
        let mut config = ai.config();
        config.enabled = false;
        ai.update_config(config, None).await.unwrap();
        assert!(!ai.is_configured());
    }
}
