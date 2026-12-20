//! OpenAI-compatible provider adapter.
//!
//! Works with the official OpenAI API and with any server that implements the
//! `/models` and `/chat/completions` streaming shape (SSE `data:` lines).
//! Capabilities are not exposed by these endpoints, so tool calling is enabled
//! only when the user explicitly asserts it; usage reporting is advertised only
//! when `stream_options.include_usage` is requested. The parser still accepts
//! usage objects some compatible servers return without that option.

use crate::build_http_client;
use crate::http::{
    error_from_response, join_url, map_stream_error, send_cancellable, DISCOVERY_TIMEOUT,
    RESPONSE_HEADERS_TIMEOUT,
};
use async_trait::async_trait;
use aurel_protocol::{
    ChatRequest, FinishReason, ModelCapabilities, ModelInfo, Provider, ProviderError,
    ProviderErrorKind, ProviderStream, Role, StreamEvent, TokenUsage, ToolCall,
};
use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

enum Upstream {
    Cancelled,
    Next(Option<Result<Vec<u8>, reqwest::Error>>),
}

#[derive(Clone, Debug)]
pub struct OpenAiConfig {
    pub id: String,
    pub display_name: String,
    pub base_url: String,
    pub api_key: Option<String>,
    /// When true, requests fail before reaching the network if no key is set.
    pub auth_required: bool,
    /// Name shown in the "missing credential" error, never a secret value.
    pub auth_hint: String,
    /// Set only when the user asserts the endpoint/model supports tools.
    pub tool_calling_supported: bool,
    pub context_window: Option<u64>,
    /// Send `stream_options.include_usage`; also drives the reported capability.
    pub include_usage: bool,
}

impl OpenAiConfig {
    pub fn new(
        id: impl Into<String>,
        display_name: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: None,
            auth_required: false,
            auth_hint: "API key".into(),
            tool_calling_supported: false,
            context_window: None,
            include_usage: false,
        }
    }

    pub fn with_api_key(mut self, api_key: Option<String>) -> Self {
        self.api_key = api_key;
        self
    }

    pub fn with_auth_required(mut self, required: bool, hint: impl Into<String>) -> Self {
        self.auth_required = required;
        self.auth_hint = hint.into();
        self
    }

    pub fn with_tool_calling(mut self, supported: bool) -> Self {
        self.tool_calling_supported = supported;
        self
    }

    pub fn with_context_window(mut self, window: Option<u64>) -> Self {
        self.context_window = window;
        self
    }

    pub fn with_include_usage(mut self, include: bool) -> Self {
        self.include_usage = include;
        self
    }
}

#[derive(Clone)]
pub struct OpenAiProvider {
    config: OpenAiConfig,
    client: reqwest::Client,
}

impl OpenAiProvider {
    pub fn new(config: OpenAiConfig) -> Self {
        Self {
            config,
            client: build_http_client(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    fn ensure_auth(&self) -> Result<(), ProviderError> {
        if self.config.auth_required && self.api_key().is_none() {
            return Err(ProviderError::new(
                ProviderErrorKind::Authentication,
                format!("no API key configured: set {}", self.config.auth_hint),
            ));
        }
        Ok(())
    }

    fn api_key(&self) -> Option<&str> {
        self.config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
    }

    fn authorize(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.api_key() {
            Some(key) => builder.bearer_auth(key),
            None => builder,
        }
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            streaming: true,
            tool_calls: self.config.tool_calling_supported,
            usage_reporting: self.config.include_usage,
            context_window: self.config.context_window,
            max_output_tokens: None,
        }
    }
}

#[async_trait]
impl Provider for OpenAiProvider {
    fn id(&self) -> &str {
        &self.config.id
    }

    fn display_name(&self) -> &str {
        &self.config.display_name
    }

    async fn discover_models(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.ensure_auth()?;
        let url = join_url(&self.config.base_url, "/models");
        let response = send_cancellable(
            self.authorize(self.client.get(&url)),
            cancel,
            DISCOVERY_TIMEOUT,
        )
        .await?;
        if !response.status().is_success() {
            return Err(error_from_response(response, cancel).await);
        }
        let bytes = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
            result = tokio::time::timeout(DISCOVERY_TIMEOUT, response.bytes()) => {
                match result {
                    Err(_) => return Err(ProviderError::new(ProviderErrorKind::Timeout, "provider /models timed out")),
                    Ok(Err(err)) => return Err(map_stream_error(err)),
                    Ok(Ok(bytes)) => bytes,
                }
            }
        };
        let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::Protocol,
                format!("provider /models returned invalid JSON: {err}"),
            )
        })?;
        let data = value.get("data").and_then(Value::as_array).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorKind::Protocol,
                "provider /models response has no 'data' array",
            )
        })?;
        let capabilities = self.capabilities();
        let mut seen = std::collections::BTreeSet::new();
        let mut models = Vec::new();
        for item in data {
            let Some(id) = item.get("id").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if id.is_empty() || !seen.insert(id.to_string()) {
                continue;
            }
            models.push(ModelInfo {
                id: id.to_string(),
                provider: self.config.id.clone(),
                display_name: None,
                capabilities: capabilities.clone(),
            });
        }
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(models)
    }

    async fn stream_chat(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.ensure_auth()?;
        if request.model.trim().is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "model must not be empty",
            ));
        }

        let mut body = Map::new();
        body.insert("model".into(), json!(request.model));
        body.insert("messages".into(), Value::Array(encode_messages(&request)?));
        body.insert("stream".into(), json!(true));
        if self.config.include_usage {
            body.insert("stream_options".into(), json!({"include_usage": true}));
        }
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
            body.insert("tool_choice".into(), json!("auto"));
        }
        if let Some(temperature) = request.temperature {
            body.insert("temperature".into(), json!(temperature));
        }
        if let Some(max_tokens) = request.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }

        let url = join_url(&self.config.base_url, "/chat/completions");
        let response = send_cancellable(
            self.authorize(self.client.post(&url).json(&Value::Object(body))),
            &cancel,
            RESPONSE_HEADERS_TIMEOUT,
        )
        .await?;
        if !response.status().is_success() {
            return Err(error_from_response(response, &cancel).await);
        }

        let mut upstream = Box::pin(response.bytes_stream());
        let stream = async_stream::try_stream! {
            let mut buffer: Vec<u8> = Vec::new();
            let mut decoder = SseDecoder::default();
            let mut eof = false;
            'outer: loop {
                if decoder.completed {
                    break;
                }
                if let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                    let mut line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
                    line_bytes.pop();
                    let line = String::from_utf8_lossy(&line_bytes).trim_end_matches('\r').to_string();
                    let (events, completed) = decoder.feed_line(&line)?;
                    for event in events {
                        yield event;
                    }
                    if completed {
                        break 'outer;
                    }
                    continue;
                }
                if eof {
                    break;
                }
                let next = tokio::select! {
                    _ = cancel.cancelled() => Upstream::Cancelled,
                    next = upstream.next() => Upstream::Next(next.map(|item| item.map(|bytes| bytes.to_vec()))),
                };
                match next {
                    Upstream::Cancelled => {
                        Err(ProviderError::cancelled())?;
                        unreachable!()
                    }
                    Upstream::Next(Some(Ok(chunk))) => buffer.extend_from_slice(&chunk),
                    Upstream::Next(Some(Err(err))) => {
                        Err(map_stream_error(err))?;
                        unreachable!()
                    }
                    Upstream::Next(None) => eof = true,
                }
            }
            if !decoder.completed {
                if !buffer.is_empty() {
                    let line = String::from_utf8_lossy(&buffer).trim_end_matches('\r').to_string();
                    buffer.clear();
                    let (events, _) = decoder.feed_line(&line)?;
                    for event in events {
                        yield event;
                    }
                }
                if !decoder.completed {
                    if !decoder.saw_data {
                        Err(ProviderError::new(
                            ProviderErrorKind::Protocol,
                            "provider stream ended without any SSE data",
                        ))?;
                    }
                    for event in decoder.finalize()? {
                        yield event;
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }
}

fn encode_messages(request: &ChatRequest) -> Result<Vec<Value>, ProviderError> {
    let mut messages = Vec::new();
    if let Some(system) = request.system.as_deref().filter(|s| !s.trim().is_empty()) {
        messages.push(json!({"role": "system", "content": system}));
    }
    for message in &request.messages {
        let value = match message.role {
            Role::System => json!({"role": "system", "content": message.content}),
            Role::User => json!({"role": "user", "content": message.content}),
            Role::Assistant => {
                if message.tool_calls.is_empty() {
                    json!({"role": "assistant", "content": message.content})
                } else {
                    let calls: Vec<Value> = message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments
                                }
                            })
                        })
                        .collect();
                    let content = if message.content.is_empty() {
                        Value::Null
                    } else {
                        Value::String(message.content.clone())
                    };
                    json!({"role": "assistant", "content": content, "tool_calls": calls})
                }
            }
            Role::Tool => {
                let Some(call_id) = message.tool_call_id.as_deref().filter(|id| !id.is_empty())
                else {
                    return Err(ProviderError::new(
                        ProviderErrorKind::InvalidRequest,
                        "tool message is missing tool_call_id",
                    ));
                };
                json!({"role": "tool", "tool_call_id": call_id, "content": message.content})
            }
        };
        messages.push(value);
    }
    Ok(messages)
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Incremental parser for the OpenAI chat-completions SSE shape.
#[derive(Default)]
struct SseDecoder {
    calls: BTreeMap<usize, PartialToolCall>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
    saw_data: bool,
    completed: bool,
}

impl SseDecoder {
    /// Feed one SSE line. Returns events ready to emit and whether the stream
    /// has completed (a `[DONE]` marker finalized all pending tool calls).
    fn feed_line(&mut self, line: &str) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
        if self.completed {
            return Ok((Vec::new(), true));
        }
        let line = line.trim();
        if line.is_empty() || line.starts_with(':') {
            return Ok((Vec::new(), false));
        }
        let Some(rest) = line.strip_prefix("data:") else {
            // `event:`, `id:`, `retry:` and unknown SSE fields are ignored.
            return Ok((Vec::new(), false));
        };
        let data = rest.trim();
        if data == "[DONE]" {
            let events = self.finalize()?;
            return Ok((events, true));
        }
        if data.is_empty() {
            return Ok((Vec::new(), false));
        }

        let value: Value = serde_json::from_str(data).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::Protocol,
                format!("provider stream returned invalid JSON: {err}"),
            )
        })?;
        self.saw_data = true;

        if let Some(error) = value.get("error").filter(|v| !v.is_null()) {
            return Err(classify_error_object(error));
        }

        if let Some(usage) = value.get("usage").filter(|v| !v.is_null()) {
            let input = usage.get("prompt_tokens").and_then(Value::as_u64);
            let output = usage.get("completion_tokens").and_then(Value::as_u64);
            let total = usage
                .get("total_tokens")
                .and_then(Value::as_u64)
                .or_else(|| match (input, output) {
                    (Some(i), Some(o)) => Some(i.saturating_add(o)),
                    _ => None,
                });
            if input.is_some() || output.is_some() || total.is_some() {
                self.usage = Some(TokenUsage {
                    input_tokens: input,
                    output_tokens: output,
                    total_tokens: total,
                });
            }
        }

        let mut events = Vec::new();
        let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return Ok((events, false));
        };
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
        let Some(delta) = choice.get("delta") else {
            return Ok((events, false));
        };

        match delta.get("content") {
            Some(Value::String(content)) if !content.is_empty() => {
                events.push(StreamEvent::TextDelta(content.clone()));
            }
            Some(Value::Array(parts)) => {
                for part in parts {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            events.push(StreamEvent::TextDelta(text.to_string()));
                        }
                    }
                }
            }
            _ => {}
        }

        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (position, call) in tool_calls.iter().enumerate() {
                if let Some(kind) = call.get("type").and_then(Value::as_str) {
                    if kind != "function" {
                        continue;
                    }
                }
                let index = call
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(position);
                let entry = self.calls.entry(index).or_default();
                if let Some(id) = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                {
                    if entry.id.is_empty() {
                        entry.id = id.to_string();
                    }
                }
                if let Some(function) = call.get("function") {
                    if let Some(name) = function.get("name").and_then(Value::as_str) {
                        entry.name.push_str(name);
                    }
                    match function.get("arguments") {
                        Some(Value::String(part)) => entry.arguments.push_str(part),
                        Some(Value::Null) | None => {}
                        Some(other) => {
                            if let Ok(text) = serde_json::to_string(other) {
                                entry.arguments.push_str(&text);
                            }
                        }
                    }
                }
            }
        }
        Ok((events, false))
    }

    fn finalize(&mut self) -> Result<Vec<StreamEvent>, ProviderError> {
        if self.completed {
            return Ok(Vec::new());
        }
        let calls = std::mem::take(&mut self.calls);
        let had_calls = !calls.is_empty();
        let mut events = Vec::new();
        for (index, call) in calls {
            if call.name.trim().is_empty() {
                return Err(ProviderError::new(
                    ProviderErrorKind::Protocol,
                    format!("provider tool call at index {index} is missing a function name"),
                ));
            }
            let id = if call.id.trim().is_empty() {
                format!("call_{}_{}", index, Uuid::new_v4().simple())
            } else {
                call.id
            };
            events.push(StreamEvent::ToolCall(ToolCall::new(
                id,
                call.name,
                call.arguments,
            )));
        }
        if let Some(usage) = self.usage.take() {
            if !usage.is_empty() {
                events.push(StreamEvent::Usage(usage));
            }
        }
        let reason = match self.finish_reason.as_deref() {
            Some("length") => FinishReason::Length,
            Some("content_filter") => FinishReason::ContentFilter,
            Some("tool_calls") | Some("function_call") => FinishReason::ToolCalls,
            Some("stop") => {
                if had_calls {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }
            }
            None => {
                if had_calls {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }
            }
            Some(other) => {
                if had_calls {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Unknown(other.to_string())
                }
            }
        };
        events.push(StreamEvent::Done(reason));
        self.completed = true;
        Ok(events)
    }
}

fn classify_error_object(error: &Value) -> ProviderError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    let lower = message.to_ascii_lowercase();
    let kind = if lower.contains("context length")
        || lower.contains("context_length")
        || lower.contains("maximum context")
        || lower.contains("too many tokens")
        || lower.contains("token limit")
    {
        ProviderErrorKind::ContextLengthExceeded
    } else if lower.contains("rate limit") || lower.contains("too many requests") {
        ProviderErrorKind::RateLimited
    } else if lower.contains("api key")
        || lower.contains("unauthorized")
        || lower.contains("authentication")
    {
        ProviderErrorKind::Authentication
    } else {
        ProviderErrorKind::InvalidRequest
    };
    ProviderError::new(kind, format!("provider stream error: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aurel_protocol::ChatMessage;

    fn data(value: Value) -> String {
        format!("data: {value}")
    }

    #[test]
    fn encodes_openai_messages_and_tool_history() {
        let request = ChatRequest {
            model: "gpt-test".into(),
            system: Some("system rules".into()),
            messages: vec![
                ChatMessage::user("hi"),
                ChatMessage::assistant_tool_calls(
                    "",
                    vec![ToolCall::new(
                        "call_1",
                        "read_file",
                        r#"{"path":"README.md"}"#,
                    )],
                ),
                ChatMessage::tool_result("call_1", "read_file", "contents"),
            ],
            tools: vec![],
            temperature: None,
            max_tokens: None,
        };
        let encoded = encode_messages(&request).unwrap();
        assert_eq!(encoded[0]["role"], "system");
        assert_eq!(encoded[1]["content"], "hi");
        assert_eq!(encoded[2]["content"], Value::Null);
        assert_eq!(
            encoded[2]["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"README.md"}"#
        );
        assert_eq!(encoded[3]["role"], "tool");
        assert_eq!(encoded[3]["tool_call_id"], "call_1");
        assert!(encoded[3].get("name").is_none());
    }

    #[test]
    fn rejects_tool_message_without_call_id() {
        let mut message = ChatMessage::tool_result("", "read_file", "x");
        message.tool_call_id = None;
        let request = ChatRequest {
            model: "m".into(),
            system: None,
            messages: vec![message],
            tools: vec![],
            temperature: None,
            max_tokens: None,
        };
        let err = encode_messages(&request).unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::InvalidRequest);
    }

    #[test]
    fn sse_stream_accumulates_text_tool_deltas_and_usage() {
        let mut decoder = SseDecoder::default();
        let lines = [
            ": keep-alive comment".to_string(),
            "event: message".to_string(),
            data(json!({"choices":[{"delta":{"role":"assistant","content":"Hel"}}]})),
            data(json!({"choices":[{"delta":{"content":"lo"}}]})),
            data(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read_file","arguments":"{\"pa"}}]}}]}),
            ),
            data(
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"README.md\"}"}}]}}]}),
            ),
            data(
                json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_b","type":"function","function":{"name":"list_dir","arguments":"{}"}}]}}]}),
            ),
            data(json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]})),
            data(
                json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14}}),
            ),
            "data: [DONE]".to_string(),
        ];
        let mut events = Vec::new();
        for line in &lines {
            let (batch, completed) = decoder.feed_line(line).unwrap();
            events.extend(batch);
            if completed {
                break;
            }
        }
        assert_eq!(events[0], StreamEvent::TextDelta("Hel".into()));
        assert_eq!(events[1], StreamEvent::TextDelta("lo".into()));
        assert_eq!(
            events[2],
            StreamEvent::ToolCall(ToolCall::new(
                "call_a",
                "read_file",
                r#"{"path":"README.md"}"#
            ))
        );
        assert_eq!(
            events[3],
            StreamEvent::ToolCall(ToolCall::new("call_b", "list_dir", "{}"))
        );
        assert_eq!(
            events[4],
            StreamEvent::Usage(TokenUsage {
                input_tokens: Some(10),
                output_tokens: Some(4),
                total_tokens: Some(14)
            })
        );
        assert_eq!(events[5], StreamEvent::Done(FinishReason::ToolCalls));
    }

    #[test]
    fn sse_stream_generates_ids_and_handles_stop_with_tool_calls() {
        let mut decoder = SseDecoder::default();
        let (_, _) = decoder
            .feed_line(&data(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"list_dir","arguments":"{\"path\":\".\"}"}}]}}]})))
            .unwrap();
        let (_, _) = decoder
            .feed_line(&data(
                json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ))
            .unwrap();
        let events = decoder.finalize().unwrap();
        match &events[0] {
            StreamEvent::ToolCall(call) => {
                assert_eq!(call.name, "list_dir");
                assert!(call.id.starts_with("call_0_"));
            }
            other => panic!("unexpected: {other:?}"),
        }
        assert_eq!(
            events.last().unwrap(),
            &StreamEvent::Done(FinishReason::ToolCalls)
        );
    }

    #[test]
    fn sse_stream_maps_finish_reasons_and_errors() {
        let mut decoder = SseDecoder::default();
        decoder
            .feed_line(&data(
                json!({"choices":[{"delta":{"content":"x"},"finish_reason":"length"}]}),
            ))
            .unwrap();
        let events = decoder.finalize().unwrap();
        assert_eq!(
            events.last().unwrap(),
            &StreamEvent::Done(FinishReason::Length)
        );

        let mut decoder = SseDecoder::default();
        let err = decoder
            .feed_line(&data(
                json!({"error":{"message":"This model's maximum context length is 4096 tokens"}}),
            ))
            .unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::ContextLengthExceeded);

        let mut decoder = SseDecoder::default();
        let err = decoder.feed_line("data: not-json").unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::Protocol);
    }

    #[test]
    fn sse_stream_handles_null_and_object_arguments() {
        let mut decoder = SseDecoder::default();
        decoder
            .feed_line(&data(json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"x","arguments":null}}]}}]})))
            .unwrap();
        decoder
            .feed_line(&data(json!({"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"name":"y","arguments":{"path":"a"}}}]}}]})))
            .unwrap();
        let events = decoder.finalize().unwrap();
        match &events[0] {
            StreamEvent::ToolCall(call) => assert_eq!(call.arguments, ""),
            other => panic!("unexpected {other:?}"),
        }
        match &events[1] {
            StreamEvent::ToolCall(call) => assert_eq!(call.arguments, r#"{"path":"a"}"#),
            other => panic!("unexpected {other:?}"),
        }
    }
}
