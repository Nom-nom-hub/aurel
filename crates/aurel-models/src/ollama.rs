//! Ollama provider adapter.
//!
//! Discovery reads `/api/tags`, then `/api/show` for every model to learn real
//! capabilities (`tools`, context length). If `/api/show` fails, the model is
//! still listed with conservative capabilities and tool calls stay disabled.

use crate::build_http_client;
use crate::http::{
    error_from_response, join_url, map_stream_error, send_cancellable, DISCOVERY_TIMEOUT,
    RESPONSE_HEADERS_TIMEOUT,
};
use async_trait::async_trait;
use aurel_protocol::{
    ChatMessage, ChatRequest, FinishReason, ModelCapabilities, ModelInfo, Provider, ProviderError,
    ProviderErrorKind, ProviderStream, Role, StreamEvent, TokenUsage, ToolCall,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

enum Upstream {
    Cancelled,
    Next(Option<Result<Vec<u8>, reqwest::Error>>),
}

#[derive(Clone)]
pub struct OllamaProvider {
    base_url: String,
    client: reqwest::Client,
}

impl OllamaProvider {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client: build_http_client(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    async fn show_model(
        &self,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<ModelCapabilities, ProviderError> {
        let url = join_url(&self.base_url, "/api/show");
        let response = send_cancellable(
            self.client.post(&url).json(&json!({"model": name})),
            cancel,
            DISCOVERY_TIMEOUT,
        )
        .await?;
        if !response.status().is_success() {
            return Err(error_from_response(response, cancel).await);
        }
        let value: Value = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
            result = tokio::time::timeout(DISCOVERY_TIMEOUT, response.json::<Value>()) => {
                match result {
                    Err(_) => return Err(ProviderError::new(ProviderErrorKind::Timeout, "Ollama /api/show timed out")),
                    Ok(Err(err)) => return Err(ProviderError::new(ProviderErrorKind::Protocol, format!("Ollama /api/show returned invalid JSON: {err}"))),
                    Ok(Ok(value)) => value,
                }
            }
        };

        let tool_calls = value
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|caps| {
                caps.iter().filter_map(Value::as_str).any(|cap| {
                    let lower = cap.to_ascii_lowercase();
                    lower == "tools" || lower == "tool_calls" || lower == "function_calling"
                })
            })
            .unwrap_or(false);

        let mut context_window = None;
        if let Some(info) = value.get("model_info").and_then(Value::as_object) {
            context_window = info.iter().find_map(|(key, val)| {
                if key == "context_length" || key.ends_with(".context_length") {
                    val.as_u64().filter(|v| *v > 0)
                } else {
                    None
                }
            });
        }
        if context_window.is_none() {
            if let Some(parameters) = value.get("parameters").and_then(Value::as_str) {
                for line in parameters.lines() {
                    let mut parts = line.split_whitespace();
                    if parts.next() == Some("num_ctx") {
                        context_window = parts
                            .next()
                            .and_then(|v| v.parse::<u64>().ok())
                            .filter(|v| *v > 0);
                        break;
                    }
                }
            }
        }

        Ok(ModelCapabilities {
            streaming: true,
            tool_calls,
            usage_reporting: true,
            context_window,
            max_output_tokens: None,
        })
    }
}

#[derive(Deserialize)]
struct OllamaTags {
    #[serde(default)]
    models: Vec<OllamaTag>,
}

#[derive(Deserialize)]
struct OllamaTag {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[async_trait]
impl Provider for OllamaProvider {
    fn id(&self) -> &str {
        "ollama"
    }

    fn display_name(&self) -> &str {
        "Ollama"
    }

    async fn discover_models(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        let url = join_url(&self.base_url, "/api/tags");
        let response = send_cancellable(self.client.get(&url), cancel, DISCOVERY_TIMEOUT).await?;
        if !response.status().is_success() {
            return Err(error_from_response(response, cancel).await);
        }
        let bytes = tokio::select! {
            _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
            result = tokio::time::timeout(DISCOVERY_TIMEOUT, response.bytes()) => {
                match result {
                    Err(_) => return Err(ProviderError::new(ProviderErrorKind::Timeout, "Ollama /api/tags timed out")),
                    Ok(Err(err)) => return Err(map_stream_error(err)),
                    Ok(Ok(bytes)) => bytes,
                }
            }
        };
        let tags: OllamaTags = serde_json::from_slice(&bytes).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::Protocol,
                format!("Ollama /api/tags returned invalid JSON: {err}"),
            )
        })?;

        let mut models = Vec::new();
        for tag in tags.models {
            let Some(name) = tag.name.or(tag.model) else {
                continue;
            };
            if name.trim().is_empty() {
                continue;
            }
            let capabilities = match self.show_model(&name, cancel).await {
                Ok(caps) => caps,
                Err(err) if err.kind == ProviderErrorKind::Cancelled => return Err(err),
                Err(_) => {
                    // The endpoint lists a model but cannot describe it. Report
                    // only what is certain: streaming works, usage fields exist
                    // in the Ollama protocol, tool calling is NOT assumed.
                    ModelCapabilities {
                        streaming: true,
                        tool_calls: false,
                        usage_reporting: true,
                        context_window: None,
                        max_output_tokens: None,
                    }
                }
            };
            models.push(ModelInfo {
                id: name.clone(),
                provider: "ollama".into(),
                display_name: Some(name),
                capabilities,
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
        if request.model.trim().is_empty() {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "model must not be empty",
            ));
        }
        let mut messages = Vec::new();
        if let Some(system) = request.system.as_deref().filter(|s| !s.trim().is_empty()) {
            messages.push(json!({"role": "system", "content": system}));
        }
        for message in &request.messages {
            messages.push(ollama_message(message)?);
        }
        let mut body = Map::new();
        body.insert("model".into(), json!(request.model));
        body.insert("messages".into(), Value::Array(messages));
        body.insert("stream".into(), json!(true));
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
        }
        let mut options = Map::new();
        if let Some(temperature) = request.temperature {
            options.insert("temperature".into(), json!(temperature));
        }
        if let Some(max_tokens) = request.max_tokens {
            options.insert("num_predict".into(), json!(max_tokens));
        }
        if !options.is_empty() {
            body.insert("options".into(), Value::Object(options));
        }

        let url = join_url(&self.base_url, "/api/chat");
        let response = send_cancellable(
            self.client.post(&url).json(&Value::Object(body)),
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
            let mut saw_done = false;
            let mut saw_tool_call = false;
            let mut eof = false;
            'outer: loop {
                // Drain complete lines before reading more bytes so no chunk is lost.
                if let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                    let mut line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
                    line_bytes.pop();
                    let line = String::from_utf8_lossy(&line_bytes).trim().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    let (events, done) = parse_ollama_line(&line, &mut saw_tool_call)?;
                    for event in events {
                        if matches!(event, StreamEvent::Done(_)) {
                            saw_done = true;
                        }
                        yield event;
                    }
                    if done {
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
            if !saw_done {
                let line = String::from_utf8_lossy(&buffer).trim().to_string();
                buffer.clear();
                if !line.is_empty() {
                    let (events, _) = parse_ollama_line(&line, &mut saw_tool_call)?;
                    for event in events {
                        if matches!(event, StreamEvent::Done(_)) {
                            saw_done = true;
                        }
                        yield event;
                    }
                }
            }
            if !saw_done {
                Err(ProviderError::new(
                    ProviderErrorKind::Protocol,
                    "Ollama stream ended before a done=true event",
                ))?;
            }
        };
        Ok(Box::pin(stream))
    }
}

fn ollama_message(message: &ChatMessage) -> Result<Value, ProviderError> {
    match message.role {
        Role::System => Ok(json!({"role": "system", "content": message.content})),
        Role::User => Ok(json!({"role": "user", "content": message.content})),
        Role::Assistant => {
            let mut value = Map::new();
            value.insert("role".into(), json!("assistant"));
            value.insert("content".into(), json!(message.content));
            if !message.tool_calls.is_empty() {
                let calls: Vec<Value> = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        let arguments = call
                            .parsed_arguments()
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({"_raw": call.arguments}));
                        json!({
                            "function": {
                                "name": call.name,
                                "arguments": arguments
                            }
                        })
                    })
                    .collect();
                value.insert("tool_calls".into(), Value::Array(calls));
            }
            Ok(Value::Object(value))
        }
        Role::Tool => {
            let tool_name = message.name.as_deref().unwrap_or("unknown_tool");
            Ok(json!({
                "role": "tool",
                "content": message.content,
                "tool_name": tool_name
            }))
        }
    }
}

#[derive(Deserialize)]
struct OllamaChunk {
    #[serde(default)]
    message: Option<OllamaChunkMessage>,
    #[serde(default)]
    done: Option<bool>,
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize)]
struct OllamaChunkMessage {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OllamaToolCall>>,
}

#[derive(Deserialize)]
struct OllamaToolCall {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<OllamaFunction>,
}

#[derive(Deserialize)]
struct OllamaFunction {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<Value>,
}

/// Parse one NDJSON line into events. Returns `(events, saw_done)`.
fn parse_ollama_line(
    line: &str,
    saw_tool_call: &mut bool,
) -> Result<(Vec<StreamEvent>, bool), ProviderError> {
    let chunk: OllamaChunk = serde_json::from_str(line).map_err(|err| {
        ProviderError::new(
            ProviderErrorKind::Protocol,
            format!("Ollama stream returned invalid JSON: {err}"),
        )
    })?;
    if let Some(error) = chunk.error {
        let lower = error.to_ascii_lowercase();
        let kind = if lower.contains("does not support tools")
            || lower.contains("tool") && lower.contains("not supported")
        {
            ProviderErrorKind::UnsupportedCapability
        } else {
            ProviderErrorKind::InvalidRequest
        };
        return Err(ProviderError::new(kind, format!("Ollama error: {error}")));
    }

    let mut events = Vec::new();
    if let Some(message) = chunk.message {
        if let Some(content) = message.content.filter(|c| !c.is_empty()) {
            events.push(StreamEvent::TextDelta(content));
        }
        if let Some(calls) = message.tool_calls {
            for call in calls {
                let Some(function) = call.function else {
                    continue;
                };
                let Some(name) = function.name.filter(|n| !n.is_empty()) else {
                    return Err(ProviderError::new(
                        ProviderErrorKind::Protocol,
                        "Ollama tool call was missing a function name",
                    ));
                };
                let arguments = match function.arguments.unwrap_or(Value::Null) {
                    Value::Null => "{}".to_string(),
                    Value::String(text) => text,
                    other => serde_json::to_string(&other).map_err(|err| {
                        ProviderError::new(
                            ProviderErrorKind::Protocol,
                            format!("could not encode Ollama tool arguments: {err}"),
                        )
                    })?,
                };
                let id = call
                    .id
                    .filter(|id| !id.trim().is_empty())
                    .unwrap_or_else(|| format!("ollama_{}", Uuid::new_v4().simple()));
                *saw_tool_call = true;
                events.push(StreamEvent::ToolCall(ToolCall::new(id, name, arguments)));
            }
        }
    }

    if chunk.done == Some(true) {
        if chunk.prompt_eval_count.is_some() || chunk.eval_count.is_some() {
            events.push(StreamEvent::Usage(TokenUsage::new(
                chunk.prompt_eval_count,
                chunk.eval_count,
            )));
        }
        let reason = if *saw_tool_call {
            FinishReason::ToolCalls
        } else {
            match chunk.done_reason.as_deref().unwrap_or("stop") {
                "stop" => FinishReason::Stop,
                "length" => FinishReason::Length,
                "content_filter" => FinishReason::ContentFilter,
                other => FinishReason::Unknown(other.to_string()),
            }
        };
        events.push(StreamEvent::Done(reason));
        return Ok((events, true));
    }
    Ok((events, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_messages_encode_tool_history() {
        let user = ollama_message(&ChatMessage::user("hi")).unwrap();
        assert_eq!(user["role"], "user");
        let call = ToolCall::new("id", "read_file", r#"{"path":"README.md"}"#);
        let assistant = ollama_message(&ChatMessage::assistant_tool_calls("", vec![call])).unwrap();
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "read_file");
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"]["path"],
            "README.md"
        );
        let tool = ollama_message(&ChatMessage::tool_result("id", "read_file", "text")).unwrap();
        assert_eq!(tool["role"], "tool");
        assert_eq!(tool["tool_name"], "read_file");
    }

    #[test]
    fn parse_line_handles_text_tools_usage_and_done() {
        let mut saw_tool = false;
        let (events, done) = parse_ollama_line(
            r#"{"message":{"role":"assistant","content":"Hel"},"done":false}"#,
            &mut saw_tool,
        )
        .unwrap();
        assert!(!done);
        assert_eq!(events, vec![StreamEvent::TextDelta("Hel".into())]);

        let (events, done) = parse_ollama_line(
            r#"{"message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"read_file","arguments":{"path":"README.md"}}}]},"done":false}"#,
            &mut saw_tool,
        )
        .unwrap();
        assert!(!done);
        assert!(saw_tool);
        match &events[0] {
            StreamEvent::ToolCall(call) => {
                assert_eq!(call.name, "read_file");
                assert_eq!(call.arguments, r#"{"path":"README.md"}"#);
                assert!(!call.id.is_empty());
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let (events, done) = parse_ollama_line(
            r#"{"done":true,"done_reason":"stop","prompt_eval_count":12,"eval_count":4}"#,
            &mut saw_tool,
        )
        .unwrap();
        assert!(done);
        assert_eq!(
            events[0],
            StreamEvent::Usage(TokenUsage::new(Some(12), Some(4)))
        );
        assert_eq!(events[1], StreamEvent::Done(FinishReason::ToolCalls));
    }

    #[test]
    fn parse_line_reports_errors_as_classes() {
        let mut saw_tool = false;
        let err = parse_ollama_line(
            r#"{"error":"registry.ollama.ai/library/x does not support tools"}"#,
            &mut saw_tool,
        )
        .unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::UnsupportedCapability);
        let err = parse_ollama_line("not json", &mut saw_tool).unwrap_err();
        assert_eq!(err.kind, ProviderErrorKind::Protocol);
        let err = parse_ollama_line(
            r#"{"message":{"content":"x"},"done":true,"done_reason":"length"}"#,
            &mut saw_tool,
        )
        .unwrap();
        assert_eq!(err.0.last(), Some(&StreamEvent::Done(FinishReason::Length)));
    }
}
