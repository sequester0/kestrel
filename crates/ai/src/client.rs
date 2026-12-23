//! OpenAI-compatible HTTP transport for legacy text completions and tool-calling chat.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use kestrel_core::{CoreError, CoreResult, SecretKey, SecretStore, ToolCallingSupport};
use kestrel_provider_http::reqwest::{
    self, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use kestrel_provider_http::{CONNECT_TIMEOUT, USER_AGENT, map_reqwest_error, map_status_error};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// Timeout applied to a complete chat completion request.
const AI_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Maximum number of body characters included in a response parsing error message.
const MAX_ERROR_BODY_CHARS: usize = 240;

/// Legacy temperature used for SQL assist and log analysis completions.
const LEGACY_TEMPERATURE: f64 = 0.2;

/// Builds the shared AI HTTP client using only the re-exported `reqwest` from
/// `kestrel-provider-http`, so the crate never links a second TLS stack.
pub(crate) fn build_ai_client() -> CoreResult<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(AI_REQUEST_TIMEOUT)
        .user_agent(USER_AGENT)
        .build()
        .map_err(map_reqwest_error)
}

/// Joins the endpoint base URL with `/chat/completions`, preserving any base path.
pub(crate) fn chat_completions_url(endpoint_url: &str) -> String {
    format!(
        "{}/chat/completions",
        endpoint_url.trim().trim_end_matches('/')
    )
}

/// Whether an endpoint can be used without an API key (local Ollama, vLLM, ...).
pub(crate) fn endpoint_allows_anonymous(endpoint_url: &str) -> bool {
    let lower = endpoint_url.trim().to_ascii_lowercase();
    if lower.starts_with("http://") {
        return true;
    }
    let Some(rest) = lower.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            host
        }
        _ => authority,
    };
    matches!(
        host,
        "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]" | "::1"
    ) || host.starts_with("127.")
}

/// One legacy prompt message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub(crate) fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
        }
    }

    pub(crate) fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }

    pub(crate) fn to_value(&self) -> Value {
        json!({ "role": self.role, "content": self.content })
    }
}

/// Serializes `messages` for a legacy completion request (with temperature).
pub(crate) fn build_legacy_payload(model: &str, messages: Vec<Value>) -> Value {
    json!({
        "model": model,
        "messages": messages,
        "temperature": LEGACY_TEMPERATURE,
    })
}

/// Serializes a tool-calling chat completion request.
///
/// `temperature` is optional and omitted unless explicitly provided so reasoning models that
/// reject or ignore `temperature` continue to work.
pub(crate) fn build_tool_chat_payload(
    model: &str,
    messages: Vec<Value>,
    tools: Vec<Value>,
    tool_choice: Option<Value>,
    temperature: Option<f64>,
    stream: bool,
) -> Value {
    let mut payload = json!({
        "model": model,
        "messages": messages,
    });
    let object = payload
        .as_object_mut()
        .expect("chat payload is always a JSON object");
    if !tools.is_empty() {
        object.insert("tools".to_string(), Value::Array(tools));
    }
    if let Some(choice) = tool_choice {
        object.insert("tool_choice".to_string(), choice);
    }
    if let Some(temperature) = temperature {
        object.insert("temperature".to_string(), json!(temperature));
    }
    if stream {
        object.insert("stream".to_string(), Value::Bool(true));
    }
    payload
}

/// One tool call requested by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolCallRequest {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Parsed assistant response for a tool-calling chat completion.
#[derive(Debug, Clone)]
pub(crate) struct ChatResponse {
    /// Verbatim assistant message object, replayed as-is on the next request.
    pub message: Value,
    /// Text content extracted from the message.
    pub content: String,
    /// Tool calls requested by the model, in order.
    pub tool_calls: Vec<ToolCallRequest>,
}

/// Callback invoked for each incremental assistant text delta.
pub(crate) type DeltaCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Internal transport abstraction so the agent loop can be tested without HTTP.
#[async_trait]
pub(crate) trait ChatTransport: Send + Sync {
    /// Runs a plain text completion with no tool definitions.
    async fn complete_text(
        &self,
        messages: Vec<Value>,
        cancel: CancellationToken,
    ) -> CoreResult<String>;

    /// Runs a tool-calling chat completion, optionally streaming text deltas to `on_delta`.
    async fn complete_chat(
        &self,
        messages: Vec<Value>,
        tools: Vec<Value>,
        tool_choice: Option<Value>,
        on_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> CoreResult<ChatResponse>;
}

/// OpenAI-compatible HTTP client bound to one endpoint/model configuration.
#[derive(Clone)]
pub(crate) struct HttpChatClient {
    client: reqwest::Client,
    endpoint_url: String,
    model: String,
    secrets: Arc<dyn SecretStore>,
}

impl HttpChatClient {
    pub(crate) fn new(
        client: reqwest::Client,
        endpoint_url: impl Into<String>,
        model: impl Into<String>,
        secrets: Arc<dyn SecretStore>,
    ) -> Self {
        Self {
            client,
            endpoint_url: endpoint_url.into(),
            model: model.into(),
            secrets,
        }
    }

    async fn resolve_api_key(&self) -> CoreResult<Option<String>> {
        let secrets = self.secrets.clone();
        let key_result = tokio::task::spawn_blocking(move || secrets.get(&SecretKey::for_ai()))
            .await
            .unwrap_or_else(|err| {
                Err(CoreError::Internal(format!(
                    "AI secret lookup task failed: {err}"
                )))
            });
        match key_result {
            Ok(key) => Ok(key
                .map(|key| key.trim().to_string())
                .filter(|key| !key.is_empty())),
            Err(err) if endpoint_allows_anonymous(&self.endpoint_url) => {
                tracing::warn!(
                    error = %err,
                    "could not read the AI API key; continuing without one for the keyless endpoint"
                );
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    async fn send_request(
        &self,
        payload: &Value,
        cancel: CancellationToken,
    ) -> CoreResult<reqwest::Response> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        let api_key = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            result = self.resolve_api_key() => result?,
        };

        let url = chat_completions_url(&self.endpoint_url);
        let mut request = self.client.post(&url).json(payload);
        if let Some(api_key) = api_key {
            request = request.header(AUTHORIZATION, format!("Bearer {api_key}"));
        }

        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CoreError::Cancelled),
            result = request.send() => result.map_err(map_reqwest_error),
        }
    }

    async fn post_payload(
        &self,
        payload: &Value,
        cancel: CancellationToken,
    ) -> CoreResult<(StatusCode, String)> {
        let response = self.send_request(payload, cancel.clone()).await?;
        let status = response.status();
        let body = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            result = response.text() => result.map_err(map_reqwest_error)?,
        };
        Ok((status, body))
    }

    /// Sends a trivial one-tool request to detect whether the endpoint accepts `tools`.
    pub(crate) async fn probe_tool_calling(
        &self,
        cancel: CancellationToken,
    ) -> CoreResult<ToolCallingSupport> {
        let ping_tool = json!({
            "type": "function",
            "function": {
                "name": "ping",
                "description": "Test tool. Echo the given value back.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "value": { "type": "string" }
                    },
                    "required": ["value"]
                }
            }
        });
        let payload = build_tool_chat_payload(
            &self.model,
            vec![json!({
                "role": "user",
                "content": "Call the ping tool with value \"pong\"."
            })],
            vec![ping_tool],
            None,
            None,
            false,
        );
        let (status, body) = self.post_payload(&payload, cancel).await?;
        classify_tool_probe_status(status, &body)
    }
}

#[async_trait]
impl ChatTransport for HttpChatClient {
    async fn complete_text(
        &self,
        messages: Vec<Value>,
        cancel: CancellationToken,
    ) -> CoreResult<String> {
        let payload = build_legacy_payload(&self.model, messages);
        let (status, body) = self.post_payload(&payload, cancel).await?;
        if !status.is_success() {
            return Err(map_status_error(status, &body));
        }
        parse_chat_completion(&body)
    }

    async fn complete_chat(
        &self,
        messages: Vec<Value>,
        tools: Vec<Value>,
        tool_choice: Option<Value>,
        on_delta: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> CoreResult<ChatResponse> {
        let streaming = on_delta.is_some();
        let payload =
            build_tool_chat_payload(&self.model, messages, tools, tool_choice, None, streaming);
        let mut response = self.send_request(&payload, cancel.clone()).await?;
        let status = response.status();
        if !status.is_success() {
            let body = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                result = response.text() => result.map_err(map_reqwest_error)?,
            };
            return Err(map_status_error(status, &body));
        }
        if !streaming {
            let body = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                result = response.text() => result.map_err(map_reqwest_error)?,
            };
            return parse_chat_response(&body);
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if !is_event_stream_content_type(content_type.as_deref()) {
            let body = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                result = response.text() => result.map_err(map_reqwest_error)?,
            };
            return parse_stream_body(content_type.as_deref(), body.as_bytes(), on_delta.as_ref());
        }

        let mut parser = SseStreamParser::new();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                result = response.chunk() => result.map_err(map_reqwest_error)?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            parser.push_chunk(&chunk, on_delta.as_ref())?;
            if parser.is_done() {
                break;
            }
        }
        parser.finish(on_delta.as_ref())
    }
}

/// Maps the HTTP result of the trivial tool probe to a capability verdict.
pub(crate) fn classify_tool_probe_status(
    status: StatusCode,
    body: &str,
) -> CoreResult<ToolCallingSupport> {
    if status.is_success() {
        return Ok(ToolCallingSupport::Native);
    }
    let code = status.as_u16();
    let lower = body.to_ascii_lowercase();
    let mentions_tool = lower.contains("tool");
    let looks_unsupported = (mentions_tool
        && (lower.contains("not supported")
            || lower.contains("unsupported")
            || lower.contains("unknown")
            || lower.contains("unrecognized")
            || lower.contains("does not support")))
        || (mentions_tool
            && (lower.contains("parameter")
                || lower.contains("field")
                || lower.contains("argument")));
    if matches!(code, 400 | 405 | 422 | 501) || looks_unsupported {
        Ok(ToolCallingSupport::Unsupported)
    } else {
        Err(map_status_error(status, body))
    }
}

#[derive(Debug, Deserialize)]
struct LegacyChatCompletionResponse {
    #[serde(default)]
    choices: Vec<LegacyChatChoice>,
}

#[derive(Debug, Deserialize)]
struct LegacyChatChoice {
    message: LegacyChatResponseMessage,
}

#[derive(Debug, Deserialize)]
struct LegacyChatResponseMessage {
    #[serde(default)]
    content: Option<String>,
}

pub(crate) fn parse_chat_completion(body: &str) -> CoreResult<String> {
    let parsed: LegacyChatCompletionResponse = serde_json::from_str(body).map_err(|err| {
        CoreError::Provider(format!(
            "invalid AI response: {err} ({})",
            body_snippet(body)
        ))
    })?;
    parsed
        .choices
        .into_iter()
        .next()
        .and_then(|choice| choice.message.content)
        .map(|content| content.trim().to_string())
        .filter(|content| !content.is_empty())
        .ok_or_else(|| CoreError::Provider("AI response contained no text".to_string()))
}

#[derive(Debug, Deserialize)]
struct RawChatCompletionResponse {
    #[serde(default)]
    choices: Vec<RawChatChoice>,
}

#[derive(Debug, Deserialize)]
struct RawChatChoice {
    #[serde(default)]
    message: Value,
}

pub(crate) fn parse_chat_response(body: &str) -> CoreResult<ChatResponse> {
    let parsed: RawChatCompletionResponse = serde_json::from_str(body).map_err(|err| {
        CoreError::Provider(format!(
            "invalid AI response: {err} ({})",
            body_snippet(body)
        ))
    })?;
    let message = parsed
        .choices
        .into_iter()
        .next()
        .map(|choice| choice.message)
        .ok_or_else(|| CoreError::Provider("AI response contained no message".to_string()))?;

    let mut message = message;
    let object = message.as_object_mut().ok_or_else(|| {
        CoreError::Provider("AI response message was not a JSON object".to_string())
    })?;
    if !object.contains_key("role") {
        object.insert("role".to_string(), Value::String("assistant".to_string()));
    }
    let content = extract_content(object.get("content"));
    let tool_calls = extract_tool_calls(object.get("tool_calls"));
    Ok(ChatResponse {
        message,
        content,
        tool_calls,
    })
}

fn extract_content(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(text) => Some(text.as_str()),
                Value::Object(object) => object.get("text").and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn extract_tool_calls(value: Option<&Value>) -> Vec<ToolCallRequest> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let object = item.as_object()?;
            let id = object
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.trim().is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{index}"));
            let function = object.get("function").and_then(Value::as_object);
            let name = function
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = match function.and_then(|function| function.get("arguments")) {
                Some(Value::String(arguments)) => arguments.clone(),
                Some(Value::Null) | None => "{}".to_string(),
                Some(other) => other.to_string(),
            };
            Some(ToolCallRequest {
                id,
                name,
                arguments,
            })
        })
        .collect()
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    call_type: String,
    name: String,
    arguments: String,
    /// Vendor fields on the tool call object (for example `extra_content`).
    extra_fields: serde_json::Map<String, Value>,
    /// Vendor fields inside the nested `function` object.
    function_extra_fields: serde_json::Map<String, Value>,
}

/// Incremental parser for OpenAI-compatible SSE chat completion streams.
///
/// Raw bytes are buffered until a full `\n`-terminated line is available so multi-byte UTF-8
/// characters split across TCP chunks decode safely.
#[derive(Default)]
pub(crate) struct SseStreamParser {
    line_buf: Vec<u8>,
    fallback_buf: Vec<u8>,
    saw_data: bool,
    saw_choices: bool,
    saw_finish_reason: bool,
    done: bool,
    content: String,
    reasoning_content: String,
    tool_calls: BTreeMap<usize, PartialToolCall>,
}

impl SseStreamParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn is_done(&self) -> bool {
        self.done
    }

    pub(crate) fn push_chunk(
        &mut self,
        chunk: &[u8],
        on_delta: Option<&DeltaCallback>,
    ) -> CoreResult<()> {
        if self.done {
            return Ok(());
        }
        self.line_buf.extend_from_slice(chunk);
        while let Some(position) = self.line_buf.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.line_buf.drain(..=position).collect();
            self.process_line_bytes(&line[..line.len() - 1], on_delta)?;
            if self.done {
                self.line_buf.clear();
                break;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self, on_delta: Option<&DeltaCallback>) -> CoreResult<ChatResponse> {
        if !self.done && !self.line_buf.is_empty() {
            let remaining = std::mem::take(&mut self.line_buf);
            self.process_line_bytes(&remaining, on_delta)?;
        }
        if !self.saw_data {
            let raw = String::from_utf8(std::mem::take(&mut self.fallback_buf)).map_err(|err| {
                CoreError::Provider(format!("AI response was not valid UTF-8: {err}"))
            })?;
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let response = parse_chat_response(trimmed)?;
                emit_full_content(&response, on_delta);
                return Ok(response);
            }
            return Err(CoreError::Provider(
                "AI stream contained no response data".to_string(),
            ));
        }
        if !self.saw_choices {
            return Err(CoreError::Provider(
                "AI stream returned no choices".to_string(),
            ));
        }
        if !self.done && !self.saw_finish_reason {
            return Err(CoreError::Provider(
                "AI stream ended before completion (truncated response)".to_string(),
            ));
        }
        Ok(self.into_response())
    }

    fn process_line_bytes(
        &mut self,
        bytes: &[u8],
        on_delta: Option<&DeltaCallback>,
    ) -> CoreResult<()> {
        let line = std::str::from_utf8(bytes).map_err(|err| {
            CoreError::Provider(format!("AI stream line was not valid UTF-8: {err}"))
        })?;
        self.process_line(line, on_delta)
    }

    fn process_line(&mut self, line: &str, on_delta: Option<&DeltaCallback>) -> CoreResult<()> {
        if self.done {
            return Ok(());
        }
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            return Ok(());
        }
        let Some(rest) = line.strip_prefix("data:") else {
            if !self.saw_data {
                self.fallback_buf.extend_from_slice(line.as_bytes());
                self.fallback_buf.push(b'\n');
            }
            return Ok(());
        };
        self.saw_data = true;
        self.fallback_buf.clear();
        let data = rest.strip_prefix(' ').unwrap_or(rest).trim();
        if data.is_empty() {
            return Ok(());
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        self.apply_stream_json(data, on_delta)
    }

    fn apply_stream_json(
        &mut self,
        data: &str,
        on_delta: Option<&DeltaCallback>,
    ) -> CoreResult<()> {
        let chunk: Value = serde_json::from_str(data).map_err(|err| {
            CoreError::Provider(format!(
                "invalid AI stream chunk: {err} ({})",
                body_snippet(data)
            ))
        })?;
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            return Err(CoreError::Provider(format!(
                "AI stream error: {}",
                stream_error_message(error)
            )));
        }
        let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
            return Ok(());
        };
        let Some(choice) = choices.first() else {
            return Ok(());
        };
        self.saw_choices = true;
        if choice
            .get("finish_reason")
            .is_some_and(|reason| !reason.is_null())
        {
            self.saw_finish_reason = true;
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(());
        };
        let piece = extract_content(delta.get("content"));
        if !piece.is_empty() {
            self.content.push_str(&piece);
            if let Some(callback) = on_delta {
                callback(&piece);
            }
        }
        if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
            self.reasoning_content.push_str(reasoning);
        }
        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (position, call) in tool_calls.iter().enumerate() {
                let Some(object) = call.as_object() else {
                    continue;
                };
                let explicit_index = object
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|value| value as usize);
                let incoming_id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty());
                let index = match explicit_index {
                    Some(index) => index,
                    None => match incoming_id {
                        Some(id) => {
                            if let Some((&existing, _)) =
                                self.tool_calls.iter().find(|(_, entry)| entry.id == id)
                            {
                                existing
                            } else if self
                                .tool_calls
                                .get(&position)
                                .is_some_and(|entry| entry.id.trim().is_empty())
                            {
                                position
                            } else {
                                self.tool_calls
                                    .keys()
                                    .next_back()
                                    .map_or(0, |last| last.saturating_add(1))
                            }
                        }
                        None => {
                            if self.tool_calls.contains_key(&position) {
                                position
                            } else {
                                self.tool_calls
                                    .keys()
                                    .next_back()
                                    .copied()
                                    .unwrap_or(position)
                            }
                        }
                    },
                };
                let entry = self.tool_calls.entry(index).or_default();
                if let Some(id) = incoming_id {
                    if entry.id.is_empty() {
                        entry.id = id.to_string();
                    } else if entry.id != id {
                        entry.id.push_str(id);
                    }
                }
                if let Some(call_type) = object
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|call_type| !call_type.trim().is_empty())
                {
                    entry.call_type = call_type.to_string();
                }
                for (key, value) in object {
                    if !matches!(key.as_str(), "index" | "id" | "type" | "function") {
                        entry.extra_fields.insert(key.clone(), value.clone());
                    }
                }
                if let Some(function) = object.get("function").and_then(Value::as_object) {
                    if let Some(name) = function
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        && (entry.name.is_empty() || entry.name != name)
                    {
                        entry.name.push_str(name);
                    }
                    if let Some(arguments) = function.get("arguments") {
                        match arguments {
                            Value::String(piece) => entry.arguments.push_str(piece),
                            Value::Null => {}
                            other => entry.arguments.push_str(&other.to_string()),
                        }
                    }
                    for (key, value) in function {
                        if !matches!(key.as_str(), "name" | "arguments") {
                            entry
                                .function_extra_fields
                                .insert(key.clone(), value.clone());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn into_response(self) -> ChatResponse {
        let mut requests = Vec::with_capacity(self.tool_calls.len());
        let mut tool_calls_json = Vec::with_capacity(self.tool_calls.len());
        for (index, partial) in self.tool_calls {
            let id = if partial.id.trim().is_empty() {
                format!("call_{index}")
            } else {
                partial.id
            };
            let arguments = if partial.arguments.is_empty() {
                "{}".to_string()
            } else {
                partial.arguments
            };
            let call_type = if partial.call_type.trim().is_empty() {
                "function".to_string()
            } else {
                partial.call_type
            };
            let name = partial.name;
            let mut function = serde_json::Map::new();
            function.insert("name".to_string(), Value::String(name.clone()));
            function.insert("arguments".to_string(), Value::String(arguments.clone()));
            for (key, value) in partial.function_extra_fields {
                function.insert(key, value);
            }
            let mut call = serde_json::Map::new();
            call.insert("id".to_string(), Value::String(id.clone()));
            call.insert("type".to_string(), Value::String(call_type));
            call.insert("function".to_string(), Value::Object(function));
            for (key, value) in partial.extra_fields {
                call.insert(key, value);
            }
            tool_calls_json.push(Value::Object(call));
            requests.push(ToolCallRequest {
                id,
                name,
                arguments,
            });
        }
        let content = self.content;
        let content_value = if content.is_empty() && !tool_calls_json.is_empty() {
            Value::Null
        } else {
            Value::String(content.clone())
        };
        let mut message = serde_json::Map::new();
        message.insert("role".to_string(), Value::String("assistant".to_string()));
        message.insert("content".to_string(), content_value);
        if !self.reasoning_content.is_empty() {
            message.insert(
                "reasoning_content".to_string(),
                Value::String(self.reasoning_content),
            );
        }
        if !tool_calls_json.is_empty() {
            message.insert("tool_calls".to_string(), Value::Array(tool_calls_json));
        }
        ChatResponse {
            message: Value::Object(message),
            content,
            tool_calls: requests,
        }
    }
}

fn stream_error_message(error: &Value) -> String {
    let raw = match error {
        Value::String(message) => message.clone(),
        Value::Object(object) => match object.get("message").and_then(Value::as_str) {
            Some(message) => message.to_string(),
            None => error.to_string(),
        },
        other => other.to_string(),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "provider returned an error".to_string()
    } else {
        body_snippet(trimmed)
    }
}

fn is_event_stream_content_type(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
}

fn emit_full_content(response: &ChatResponse, on_delta: Option<&DeltaCallback>) {
    if let Some(callback) = on_delta
        && !response.content.is_empty()
    {
        callback(&response.content);
    }
}

/// Parses a complete response body that was requested with `"stream": true`.
///
/// Servers that ignore streaming and return a plain JSON body are parsed with the regular
/// non-streaming parser, and their full content is emitted once via `on_delta`.
pub(crate) fn parse_stream_body(
    content_type: Option<&str>,
    body: &[u8],
    on_delta: Option<&DeltaCallback>,
) -> CoreResult<ChatResponse> {
    if is_event_stream_content_type(content_type) {
        let mut parser = SseStreamParser::new();
        parser.push_chunk(body, on_delta)?;
        return parser.finish(on_delta);
    }
    let text = std::str::from_utf8(body)
        .map_err(|err| CoreError::Provider(format!("AI response was not valid UTF-8: {err}")))?;
    if text.trim_start().starts_with('{') {
        let response = parse_chat_response(text)?;
        emit_full_content(&response, on_delta);
        return Ok(response);
    }
    let mut parser = SseStreamParser::new();
    parser.push_chunk(body, on_delta)?;
    parser.finish(on_delta)
}

pub(crate) fn body_snippet(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_ERROR_BODY_CHARS {
        return collapsed;
    }
    let mut snippet: String = collapsed.chars().take(MAX_ERROR_BODY_CHARS - 1).collect();
    snippet.push('…');
    snippet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_completions_url_preserves_base_path_and_trims_slashes() {
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://localhost:11434/v1/"),
            "http://localhost:11434/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://gateway.internal/openai//"),
            "https://gateway.internal/openai/chat/completions"
        );
    }

    #[test]
    fn anonymous_endpoint_detection_allows_local_and_plaintext_endpoints() {
        assert!(endpoint_allows_anonymous("http://localhost:11434/v1"));
        assert!(endpoint_allows_anonymous("http://gateway.internal/v1"));
        assert!(endpoint_allows_anonymous("https://localhost:11434/v1"));
        assert!(endpoint_allows_anonymous("https://127.0.0.1:8443/v1"));
        assert!(endpoint_allows_anonymous("https://[::1]:8443/v1"));
        assert!(!endpoint_allows_anonymous("https://api.openai.com/v1"));
        assert!(!endpoint_allows_anonymous("https://gateway.internal/v1"));
    }

    #[test]
    fn parses_openai_chat_completion() {
        let body = r#"{"id":"chatcmpl-1","choices":[{"index":0,"message":{"role":"assistant","content":"```sql\nSELECT 1;\n```\nReturns one row."}}]}"#;
        assert_eq!(
            parse_chat_completion(body).unwrap(),
            "```sql\nSELECT 1;\n```\nReturns one row."
        );
    }

    #[test]
    fn chat_completion_without_content_is_an_error() {
        let empty = r#"{"choices":[]}"#;
        assert!(matches!(
            parse_chat_completion(empty),
            Err(CoreError::Provider(_))
        ));
        let null_content = r#"{"choices":[{"message":{"content":null}}]}"#;
        assert!(matches!(
            parse_chat_completion(null_content),
            Err(CoreError::Provider(_))
        ));
        let garbage = "not json";
        assert!(matches!(
            parse_chat_completion(garbage),
            Err(CoreError::Provider(_))
        ));
    }

    #[test]
    fn legacy_payload_keeps_temperature_and_messages() {
        let payload = build_legacy_payload(
            "gpt-4o-mini",
            vec![
                ChatMessage::system("sys").to_value(),
                ChatMessage::user("hi").to_value(),
            ],
        );
        assert_eq!(payload["model"], "gpt-4o-mini");
        assert_eq!(payload["messages"][0]["role"], "system");
        assert_eq!(payload["messages"][1]["content"], "hi");
        assert_eq!(payload["temperature"], 0.2);
    }

    #[test]
    fn tool_chat_payload_omits_temperature_and_includes_tools() {
        let tools = vec![json!({"type": "function", "function": {"name": "ping"}})];
        let messages = vec![json!({"role": "user", "content": "hi"})];
        let payload = build_tool_chat_payload(
            "reasoning-model",
            messages.clone(),
            tools.clone(),
            Some(json!("none")),
            None,
            false,
        );
        assert_eq!(payload["model"], "reasoning-model");
        assert!(payload.get("temperature").is_none());
        assert_eq!(payload["tools"], json!(tools));
        assert_eq!(payload["tool_choice"], "none");
        assert_eq!(payload["messages"], json!(messages));
        assert!(payload.get("stream").is_none());
    }

    #[test]
    fn tool_chat_payload_allows_explicit_temperature() {
        let payload = build_tool_chat_payload("m", Vec::new(), Vec::new(), None, Some(0.1), false);
        assert_eq!(payload["temperature"], 0.1);
        assert!(payload.get("tools").is_none());
        assert!(payload.get("tool_choice").is_none());
        assert!(payload.get("stream").is_none());
    }

    #[test]
    fn tool_chat_payload_sets_stream_true_when_requested() {
        let payload = build_tool_chat_payload("m", Vec::new(), Vec::new(), None, None, true);
        assert_eq!(payload["stream"], true);
    }

    #[test]
    fn parses_tool_call_response_and_preserves_vendor_fields() {
        let body = r#"{
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "private chain",
                    "tool_calls": [{
                        "id": "call_abc",
                        "type": "function",
                        "function": {
                            "name": "sql_probe",
                            "arguments": "{\"connection\":\"c1\",\"sql\":\"SELECT 1\"}"
                        }
                    }]
                }
            }]
        }"#;
        let response = parse_chat_response(body).unwrap();
        assert_eq!(response.content, "");
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_abc");
        assert_eq!(response.tool_calls[0].name, "sql_probe");
        assert_eq!(
            response.tool_calls[0].arguments,
            "{\"connection\":\"c1\",\"sql\":\"SELECT 1\"}"
        );
        assert_eq!(response.message["reasoning_content"], "private chain");
        assert_eq!(response.message["tool_calls"][0]["id"], "call_abc");
    }

    #[test]
    fn parses_text_content_and_array_content_parts() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"hello"}}]}"#;
        let response = parse_chat_response(body).unwrap();
        assert_eq!(response.content, "hello");
        assert!(response.tool_calls.is_empty());

        let parts = r#"{"choices":[{"message":{"role":"assistant","content":[{"type":"text","text":"he"},{"type":"text","text":"llo"}]}}]}"#;
        let response = parse_chat_response(parts).unwrap();
        assert_eq!(response.content, "hello");
    }

    #[test]
    fn classifies_tool_probe_http_results() {
        assert_eq!(
            classify_tool_probe_status(StatusCode::OK, "{}").unwrap(),
            ToolCallingSupport::Native
        );
        assert_eq!(
            classify_tool_probe_status(
                StatusCode::BAD_REQUEST,
                r#"{"error":"tools are not supported by this model"}"#
            )
            .unwrap(),
            ToolCallingSupport::Unsupported
        );
        assert_eq!(
            classify_tool_probe_status(StatusCode::UNPROCESSABLE_ENTITY, "").unwrap(),
            ToolCallingSupport::Unsupported
        );
        assert!(matches!(
            classify_tool_probe_status(StatusCode::UNAUTHORIZED, "bad key"),
            Err(CoreError::Auth(_))
        ));
        assert!(matches!(
            classify_tool_probe_status(StatusCode::INTERNAL_SERVER_ERROR, "boom"),
            Err(CoreError::Provider(_))
        ));
    }

    #[test]
    fn legacy_completion_parse_rejects_missing_message() {
        assert!(matches!(
            parse_chat_response(r#"{"choices":[]}"#),
            Err(CoreError::Provider(_))
        ));
        assert!(matches!(
            parse_chat_response(r#"{"choices":[{"message":"text"}]}"#),
            Err(CoreError::Provider(_))
        ));
    }

    fn delta_sink() -> (DeltaCallback, Arc<std::sync::Mutex<Vec<String>>>) {
        let deltas = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = deltas.clone();
        let callback: DeltaCallback = Arc::new(move |delta: &str| {
            sink.lock().unwrap().push(delta.to_string());
        });
        (callback, deltas)
    }

    #[test]
    fn sse_parser_handles_utf8_split_mid_character_and_mid_line() {
        let body = concat!(
            ": keepalive\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Merhaba \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"dünya 🌍\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (callback, deltas) = delta_sink();
        let mut parser = SseStreamParser::new();
        for byte in body.as_bytes() {
            parser
                .push_chunk(std::slice::from_ref(byte), Some(&callback))
                .unwrap();
        }
        assert!(parser.is_done());
        let response = parser.finish(Some(&callback)).unwrap();
        assert_eq!(response.content, "Merhaba dünya 🌍");
        assert_eq!(response.message["content"], "Merhaba dünya 🌍");
        assert_eq!(
            *deltas.lock().unwrap(),
            vec!["Merhaba ".to_string(), "dünya 🌍".to_string()]
        );
    }

    #[test]
    fn sse_parser_assembles_interleaved_tool_calls_by_index() {
        let chunks = [
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \",\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"sql_probe\",\"arguments\":\"{\\\"connection\\\":\\\"c1\\\",\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"more\",\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"sql_describe\",\"arguments\":\"{\\\"connection\\\":\\\"c1\\\",\\\"objects\\\":[\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"sql\\\":\\\"SELECT 1\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"\\\"public.players\\\"]}\"}}]}}]}\n\ndata: [DONE]\n\n",
        ];
        let (callback, deltas) = delta_sink();
        let mut parser = SseStreamParser::new();
        for chunk in chunks {
            parser
                .push_chunk(chunk.as_bytes(), Some(&callback))
                .unwrap();
        }
        assert!(parser.is_done());
        let response = parser.finish(Some(&callback)).unwrap();
        assert_eq!(response.content, "");
        assert!(deltas.lock().unwrap().is_empty());
        assert_eq!(response.tool_calls.len(), 2);
        assert_eq!(response.tool_calls[0].id, "call_a");
        assert_eq!(response.tool_calls[0].name, "sql_probe");
        assert_eq!(
            response.tool_calls[0].arguments,
            "{\"connection\":\"c1\",\"sql\":\"SELECT 1\"}"
        );
        assert_eq!(response.tool_calls[1].id, "call_b");
        assert_eq!(response.tool_calls[1].name, "sql_describe");
        assert_eq!(
            response.tool_calls[1].arguments,
            "{\"connection\":\"c1\",\"objects\":[\"public.players\"]}"
        );
        assert!(response.message["content"].is_null());
        assert_eq!(response.message["reasoning_content"], "think more");
        assert_eq!(response.message["tool_calls"][0]["id"], "call_a");
        assert_eq!(
            response.message["tool_calls"][1]["function"]["arguments"],
            "{\"connection\":\"c1\",\"objects\":[\"public.players\"]}"
        );
    }

    #[test]
    fn sse_parser_stops_on_done_and_ignores_keepalive_comments() {
        let (callback, deltas) = delta_sink();
        let mut parser = SseStreamParser::new();
        parser
            .push_chunk(b": keepalive\n\n", Some(&callback))
            .unwrap();
        assert!(!parser.is_done());
        parser
            .push_chunk(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
                Some(&callback),
            )
            .unwrap();
        parser
            .push_chunk(b"data: [DONE]\n\n", Some(&callback))
            .unwrap();
        assert!(parser.is_done());
        parser
            .push_chunk(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"ignored\"}}]}\n\n",
                Some(&callback),
            )
            .unwrap();
        let response = parser.finish(Some(&callback)).unwrap();
        assert_eq!(response.content, "hello");
        assert_eq!(*deltas.lock().unwrap(), vec!["hello".to_string()]);
    }

    #[test]
    fn stream_body_falls_back_to_plain_json_response() {
        let json = r#"{"choices":[{"message":{"role":"assistant","content":"fallback answer","tool_calls":[{"id":"call_x","type":"function","function":{"name":"list_connections","arguments":"{}"}}]}}]}"#;
        let (callback, deltas) = delta_sink();
        let response =
            parse_stream_body(Some("application/json"), json.as_bytes(), Some(&callback)).unwrap();
        assert_eq!(response.content, "fallback answer");
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_x");
        assert_eq!(*deltas.lock().unwrap(), vec!["fallback answer".to_string()]);

        // Even if the server mislabels a plain JSON body as an event stream, fall back cleanly.
        let (callback, deltas) = delta_sink();
        let mut parser = SseStreamParser::new();
        parser.push_chunk(json.as_bytes(), Some(&callback)).unwrap();
        let response = parser.finish(Some(&callback)).unwrap();
        assert_eq!(response.content, "fallback answer");
        assert_eq!(*deltas.lock().unwrap(), vec!["fallback answer".to_string()]);
    }

    #[test]
    fn sse_parser_surfaces_provider_error_chunks() {
        let mut parser = SseStreamParser::new();
        let err = parser
            .push_chunk(b"data: {\"error\":{\"message\":\"overloaded\"}}\n\n", None)
            .unwrap_err();
        match err {
            CoreError::Provider(message) => {
                assert!(message.contains("overloaded"), "{message}");
            }
            other => panic!("expected provider error, got {other:?}"),
        }
    }

    #[test]
    fn sse_parser_rejects_stream_without_choices() {
        for body in [
            "data: {\"choices\":[]}\n\ndata: [DONE]\n\n",
            "data: {\"id\":\"chatcmpl-1\"}\n\ndata: [DONE]\n\n",
        ] {
            let mut parser = SseStreamParser::new();
            parser.push_chunk(body.as_bytes(), None).unwrap();
            assert!(matches!(parser.finish(None), Err(CoreError::Provider(_))));
        }
    }

    #[test]
    fn sse_parser_rejects_truncated_stream_and_accepts_finish_reason() {
        let mut truncated = SseStreamParser::new();
        truncated
            .push_chunk(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
                None,
            )
            .unwrap();
        assert!(matches!(
            truncated.finish(None),
            Err(CoreError::Provider(_))
        ));

        let mut finished = SseStreamParser::new();
        finished
            .push_chunk(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n",
                None,
            )
            .unwrap();
        let response = finished.finish(None).unwrap();
        assert_eq!(response.content, "hello");
    }

    #[test]
    fn sse_parser_handles_indexless_tool_calls_duplicate_names_and_vendor_fields() {
        let chunks = [
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"type\":\"function\",\"function\":{\"name\":\"sql_probe\",\"arguments\":\"{\\\"connection\\\":\",\"function_extra\":\"kept\"},\"extra_content\":{\"google\":{\"thought_signature\":\"sig-123\"}}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"function\":{\"name\":\"sql_probe\",\"arguments\":\"\\\"c1\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_b\",\"type\":\"function\",\"function\":{\"name\":\"sql_describe\",\"arguments\":\"{}\"}}]}}]}\n\ndata: [DONE]\n\n",
        ];
        let mut parser = SseStreamParser::new();
        for chunk in chunks {
            parser.push_chunk(chunk.as_bytes(), None).unwrap();
        }
        let response = parser.finish(None).unwrap();
        assert_eq!(response.tool_calls.len(), 2);
        assert_eq!(response.tool_calls[0].id, "call_a");
        assert_eq!(response.tool_calls[0].name, "sql_probe");
        assert_eq!(response.tool_calls[0].arguments, "{\"connection\":\"c1\"}");
        assert_eq!(response.tool_calls[1].id, "call_b");
        assert_eq!(response.tool_calls[1].name, "sql_describe");
        let first_call = &response.message["tool_calls"][0];
        assert_eq!(
            first_call["extra_content"]["google"]["thought_signature"],
            "sig-123"
        );
        assert_eq!(first_call["function"]["function_extra"], "kept");
    }
}
