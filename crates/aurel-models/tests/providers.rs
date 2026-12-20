//! Integration tests for the real HTTP adapters against a local test server.
//! No paid API or external network is used.

use aurel_models::{OllamaProvider, OpenAiConfig, OpenAiProvider};
use aurel_protocol::{
    ChatMessage, ChatRequest, FinishReason, Provider, ProviderErrorKind, StreamEvent, ToolCall,
    ToolDefinition,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl RecordedRequest {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

struct ResponsePlan {
    status: &'static str,
    content_type: &'static str,
    body: String,
    stream: bool,
    chunk_size: usize,
    hold_open_ms: u64,
}

impl ResponsePlan {
    fn json(status: &'static str, body: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.to_string(),
            stream: false,
            chunk_size: 64,
            hold_open_ms: 0,
        }
    }

    fn sse(status: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "text/event-stream",
            body: body.into(),
            stream: true,
            chunk_size: 23,
            hold_open_ms: 0,
        }
    }

    fn ndjson(status: &'static str, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/x-ndjson",
            body: body.into(),
            stream: true,
            chunk_size: 19,
            hold_open_ms: 0,
        }
    }

    fn hold_open(mut self, ms: u64) -> Self {
        self.hold_open_ms = ms;
        self
    }

    fn chunks(mut self, size: usize) -> Self {
        self.chunk_size = size.max(1);
        self
    }
}

async fn spawn_server(plans: Vec<ResponsePlan>) -> (String, JoinHandle<Vec<RecordedRequest>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut captured = Vec::new();
        for plan in plans {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let request = read_request(&mut socket).await;
            captured.push(request);
            send_plan(&mut socket, &plan).await;
            let _ = socket.shutdown().await;
        }
        captured
    });
    (format!("http://{addr}"), handle)
}

async fn read_request(socket: &mut TcpStream) -> RecordedRequest {
    let mut buffer = Vec::new();
    let mut temp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        let read = socket.read(&mut temp).await.unwrap_or(0);
        if read == 0 {
            break buffer.len();
        }
        buffer.extend_from_slice(&temp[..read]);
    };
    let header_text = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = header_text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut first_parts = first.split_whitespace();
    let method = first_parts.next().unwrap_or("").to_string();
    let path = first_parts.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            headers.insert(key.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let body_start = (header_end + 4).min(buffer.len());
    while buffer.len() < body_start + content_length {
        let read = socket.read(&mut temp).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&temp[..read]);
    }
    let body_end = (body_start + content_length).min(buffer.len());
    let body = String::from_utf8_lossy(&buffer[body_start..body_end]).to_string();
    RecordedRequest {
        method,
        path,
        headers,
        body,
    }
}

async fn send_plan(socket: &mut TcpStream, plan: &ResponsePlan) {
    if plan.stream {
        let headers = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
            plan.status, plan.content_type
        );
        if socket.write_all(headers.as_bytes()).await.is_err() {
            return;
        }
        let _ = socket.flush().await;
        for chunk in plan.body.as_bytes().chunks(plan.chunk_size) {
            if socket.write_all(chunk).await.is_err() {
                return;
            }
            let _ = socket.flush().await;
            tokio::time::sleep(Duration::from_millis(4)).await;
        }
        if plan.hold_open_ms > 0 {
            tokio::time::sleep(Duration::from_millis(plan.hold_open_ms)).await;
        }
    } else {
        let headers = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            plan.status,
            plan.content_type,
            plan.body.len()
        );
        let _ = socket.write_all(headers.as_bytes()).await;
        let _ = socket.write_all(plan.body.as_bytes()).await;
        let _ = socket.flush().await;
    }
}

async fn collect(
    stream: aurel_protocol::ProviderStream,
) -> Vec<Result<StreamEvent, aurel_protocol::ProviderError>> {
    let mut stream = stream;
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item);
    }
    events
}

fn simple_request(model: &str) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        system: Some("Follow the rules.".into()),
        messages: vec![ChatMessage::user("hello")],
        tools: vec![ToolDefinition {
            name: "read_file".into(),
            description: "Read a project file".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
        }],
        temperature: None,
        max_tokens: None,
    }
}

// ---------------------------------------------------------------------------
// Ollama
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ollama_discovers_models_and_real_capabilities() {
    let tags = json!({
        "models": [
            {"name": "qwen2.5-coder:latest", "model": "qwen2.5-coder:latest"},
            {"name": "plain:7b", "model": "plain:7b"}
        ]
    });
    let show_qwen = json!({
        "capabilities": ["completion", "tools"],
        "model_info": {"general.architecture": "qwen2", "qwen2.context_length": 32768},
        "parameters": "num_ctx 4096"
    });
    let show_plain = json!({
        "capabilities": ["completion"],
        "parameters": "num_ctx 2048\ntemperature 0.7"
    });
    let (base, server) = spawn_server(vec![
        ResponsePlan::json("200 OK", tags),
        ResponsePlan::json("200 OK", show_qwen),
        ResponsePlan::json("200 OK", show_plain),
    ])
    .await;
    let provider = OllamaProvider::new(format!("{base}/"));
    let models = provider
        .discover_models(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "plain:7b");
    assert!(!models[0].capabilities.tool_calls);
    assert_eq!(models[0].capabilities.context_window, Some(2048));
    assert!(models[0].capabilities.streaming);
    assert!(models[0].capabilities.usage_reporting);

    assert_eq!(models[1].id, "qwen2.5-coder:latest");
    assert!(models[1].capabilities.tool_calls);
    assert_eq!(models[1].capabilities.context_window, Some(32768));

    let requests = server.await.unwrap();
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/api/tags");
    assert_eq!(requests[1].path, "/api/show");
    assert_eq!(requests[1].json()["model"], "qwen2.5-coder:latest");
    assert_eq!(requests[2].json()["model"], "plain:7b");
}

#[tokio::test]
async fn ollama_show_failure_never_assumes_tool_calling() {
    let tags = json!({"models": [{"name": "mystery:latest"}]});
    let (base, _server) = spawn_server(vec![
        ResponsePlan::json("200 OK", tags),
        ResponsePlan::json("500 Internal Server Error", json!({"error": "cannot show"})),
    ])
    .await;
    let provider = OllamaProvider::new(base);
    let models = provider
        .discover_models(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(models.len(), 1);
    let caps = &models[0].capabilities;
    assert!(caps.streaming);
    assert!(
        !caps.tool_calls,
        "tool calling must not be assumed after /api/show fails"
    );
    assert_eq!(caps.context_window, None);
}

#[tokio::test]
async fn ollama_streams_text_tool_calls_usage_and_honors_request_shape() {
    let body = [
        json!({"message": {"role": "assistant", "content": "Reading "}, "done": false}).to_string(),
        json!({"message": {"role": "assistant", "content": "README."}, "done": false}).to_string(),
        json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "read_file", "arguments": {"path": "README.md"}}}]}, "done": false}).to_string(),
        json!({"model": "qwen2.5-coder", "done": true, "done_reason": "stop", "prompt_eval_count": 20, "eval_count": 7}).to_string(),
    ]
    .join("\n")
        + "\n";
    let (base, server) = spawn_server(vec![ResponsePlan::ndjson("200 OK", body)]).await;
    let provider = OllamaProvider::new(base);
    let stream = provider
        .stream_chat(simple_request("qwen2.5-coder"), CancellationToken::new())
        .await
        .unwrap();
    let events: Vec<StreamEvent> = collect(stream)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(events[0], StreamEvent::TextDelta("Reading ".into()));
    assert_eq!(events[1], StreamEvent::TextDelta("README.".into()));
    match &events[2] {
        StreamEvent::ToolCall(call) => {
            assert_eq!(call.name, "read_file");
            assert_eq!(call.arguments, r#"{"path":"README.md"}"#);
            assert!(!call.id.is_empty());
        }
        other => panic!("expected tool call, got {other:?}"),
    }
    assert_eq!(
        events[3],
        StreamEvent::Usage(aurel_protocol::TokenUsage::new(Some(20), Some(7)))
    );
    assert_eq!(events[4], StreamEvent::Done(FinishReason::ToolCalls));

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/api/chat");
    let sent = requests[0].json();
    assert_eq!(sent["model"], "qwen2.5-coder");
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["messages"][0]["content"], "Follow the rules.");
    assert_eq!(sent["messages"][1]["role"], "user");
    assert_eq!(sent["tools"][0]["type"], "function");
    assert_eq!(sent["tools"][0]["function"]["name"], "read_file");
    assert!(sent.get("options").is_none());
}

#[tokio::test]
async fn ollama_classifies_http_errors() {
    let (base, server) = spawn_server(vec![
        ResponsePlan::json("500 Internal Server Error", json!({"error": "boom"})),
        ResponsePlan::json("404 Not Found", json!({"error": "model 'x' not found"})),
        ResponsePlan::json("429 Too Many Requests", json!({"error": "slow down"})),
        ResponsePlan::json("401 Unauthorized", json!({"error": "no"})),
    ])
    .await;
    let provider = OllamaProvider::new(base);
    let mut kinds = Vec::new();
    for _ in 0..4 {
        let result = provider
            .stream_chat(simple_request("missing"), CancellationToken::new())
            .await;
        let err = match result {
            Ok(_) => panic!("expected an error"),
            Err(err) => err,
        };
        kinds.push(err.kind);
        assert!(err.status.is_some());
    }
    assert_eq!(
        kinds,
        vec![
            ProviderErrorKind::Server,
            ProviderErrorKind::NotFound,
            ProviderErrorKind::RateLimited,
            ProviderErrorKind::Authentication
        ]
    );
    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 4);
}

#[tokio::test]
async fn ollama_cancel_interrupts_an_open_stream() {
    let body = json!({"message": {"role": "assistant", "content": "partial"}, "done": false})
        .to_string()
        + "\n";
    let (base, server) =
        spawn_server(vec![ResponsePlan::ndjson("200 OK", body).hold_open(3000)]).await;
    let provider = OllamaProvider::new(base);
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream_chat(simple_request("m"), cancel.clone())
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, StreamEvent::TextDelta("partial".into()));
    let started = Instant::now();
    cancel.cancel();
    let next = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("stream must stop promptly after cancellation")
        .unwrap();
    assert_eq!(next.unwrap_err().kind, ProviderErrorKind::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(1));
    server.abort();
}

// ---------------------------------------------------------------------------
// OpenAI-compatible
// ---------------------------------------------------------------------------

fn openai_provider(base: &str, tool_calling: bool, include_usage: bool) -> OpenAiProvider {
    OpenAiProvider::new(
        OpenAiConfig::new("openai-compatible", "OpenAI-compatible", base)
            .with_api_key(Some("sk-test-secret".into()))
            .with_auth_required(true, "TEST_API_KEY")
            .with_tool_calling(tool_calling)
            .with_context_window(Some(128_000))
            .with_include_usage(include_usage),
    )
}

#[tokio::test]
async fn openai_discovers_models_and_reports_only_asserted_capabilities() {
    let models_body =
        json!({"object": "list", "data": [{"id": "gpt-b"}, {"id": "gpt-a"}, {"id": "gpt-a"}]});
    let conservative_body = json!({"data": [{"id": "local-model"}]});
    let (base, server) = spawn_server(vec![ResponsePlan::json("200 OK", models_body)]).await;

    let provider = openai_provider(&base, true, true);
    let models = provider
        .discover_models(&CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["gpt-a", "gpt-b"]
    );
    assert!(models[0].capabilities.tool_calls);
    assert!(models[0].capabilities.usage_reporting);
    assert_eq!(models[0].capabilities.context_window, Some(128_000));
    assert!(models[0].capabilities.streaming);

    // Default configuration asserts nothing about tools or usage reporting.
    let (base2, server2) =
        spawn_server(vec![ResponsePlan::json("200 OK", conservative_body)]).await;
    let conservative = aurel_models::OpenAiProvider::new(
        OpenAiConfig::new("openai-compatible", "compatible", &base2).with_api_key(Some("k".into())),
    );
    let models = conservative
        .discover_models(&CancellationToken::new())
        .await
        .unwrap();
    assert!(!models[0].capabilities.tool_calls);
    assert!(!models[0].capabilities.usage_reporting);
    assert_eq!(models[0].capabilities.context_window, None);

    let requests = server.await.unwrap();
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/models");
    assert_eq!(
        requests[0].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-test-secret")
    );
    let requests2 = server2.await.unwrap();
    assert_eq!(requests2[0].path, "/models");
}

#[tokio::test]
async fn openai_streams_sse_text_tool_deltas_usage_and_request_shape() {
    let sse = [
        json!({"choices": [{"delta": {"role": "assistant", "content": "Hel"}}]}).to_string(),
        json!({"choices": [{"delta": {"content": "lo"}}]}).to_string(),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_a", "type": "function", "function": {"name": "read_file", "arguments": "{\"pa"}}]}}]}).to_string(),
        json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "th\":\"README.md\"}"}}]}}]}).to_string(),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}).to_string(),
        json!({"choices": [], "usage": {"prompt_tokens": 11, "completion_tokens": 5, "total_tokens": 16}}).to_string(),
    ]
    .into_iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>()
        + "data: [DONE]\n\n";
    let (base, server) = spawn_server(vec![ResponsePlan::sse("200 OK", sse).chunks(17)]).await;
    let provider = openai_provider(&base, true, true);
    let stream = provider
        .stream_chat(simple_request("gpt-test"), CancellationToken::new())
        .await
        .unwrap();
    let events: Vec<StreamEvent> = collect(stream)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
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
        StreamEvent::Usage(aurel_protocol::TokenUsage {
            input_tokens: Some(11),
            output_tokens: Some(5),
            total_tokens: Some(16)
        })
    );
    assert_eq!(events[4], StreamEvent::Done(FinishReason::ToolCalls));

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/chat/completions");
    assert_eq!(
        requests[0].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-test-secret")
    );
    let sent = requests[0].json();
    assert_eq!(sent["model"], "gpt-test");
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["stream_options"]["include_usage"], true);
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["tools"][0]["function"]["name"], "read_file");
    assert_eq!(sent["tool_choice"], "auto");
}

#[tokio::test]
async fn openai_without_usage_option_omits_it_but_accepts_opportunistic_usage() {
    let sse = [
        json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]}).to_string(),
        json!({"choices": [], "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}).to_string(),
    ]
    .into_iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>()
        + "data: [DONE]\n\n";
    let (base, server) = spawn_server(vec![ResponsePlan::sse("200 OK", sse)]).await;
    let provider = openai_provider(&base, false, false);
    let stream = provider
        .stream_chat(simple_request("local-model"), CancellationToken::new())
        .await
        .unwrap();
    let events: Vec<StreamEvent> = collect(stream)
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert!(events.contains(&StreamEvent::TextDelta("ok".into())));
    assert!(events
        .iter()
        .any(|e| matches!(e, StreamEvent::Usage(u) if u.total_tokens == Some(5))));
    let requests = server.await.unwrap();
    let sent = requests[0].json();
    assert!(sent.get("stream_options").is_none());
}

#[tokio::test]
async fn openai_classifies_errors_and_missing_auth() {
    // Missing auth fails before any network request.
    let no_key = OpenAiProvider::new(
        OpenAiConfig::new("openai", "OpenAI", "http://127.0.0.1:9/v1")
            .with_auth_required(true, "MY_TEST_KEY"),
    );
    let err = no_key
        .discover_models(&CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Authentication);
    assert!(err.message.contains("MY_TEST_KEY"));
    let err = match no_key
        .stream_chat(simple_request("m"), CancellationToken::new())
        .await
    {
        Ok(_) => panic!("missing auth must fail"),
        Err(err) => err,
    };
    assert_eq!(err.kind, ProviderErrorKind::Authentication);

    let (base, server) = spawn_server(vec![
        ResponsePlan::json(
            "400 Bad Request",
            json!({"error": {"message": "This model's maximum context length is 4096 tokens"}}),
        ),
        ResponsePlan::json(
            "401 Unauthorized",
            json!({"error": {"message": "Incorrect API key provided"}}),
        ),
        ResponsePlan::json(
            "500 Internal Server Error",
            json!({"error": {"message": "server exploded"}}),
        ),
    ])
    .await;
    let provider = openai_provider(&base, false, false);
    let mut kinds = Vec::new();
    for _ in 0..3 {
        let err = match provider
            .stream_chat(simple_request("m"), CancellationToken::new())
            .await
        {
            Ok(_) => panic!("expected error"),
            Err(err) => err,
        };
        kinds.push(err.kind);
    }
    assert_eq!(
        kinds,
        vec![
            ProviderErrorKind::ContextLengthExceeded,
            ProviderErrorKind::Authentication,
            ProviderErrorKind::Server
        ]
    );
    assert_eq!(server.await.unwrap().len(), 3);
}

#[tokio::test]
async fn openai_cancel_interrupts_an_open_sse_stream() {
    let sse = format!(
        "data: {}\n\n",
        json!({"choices": [{"delta": {"content": "partial"}}]})
    );
    let (base, server) = spawn_server(vec![ResponsePlan::sse("200 OK", sse).hold_open(3000)]).await;
    let provider = openai_provider(&base, false, false);
    let cancel = CancellationToken::new();
    let mut stream = provider
        .stream_chat(simple_request("m"), cancel.clone())
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(first, StreamEvent::TextDelta("partial".into()));
    let started = Instant::now();
    cancel.cancel();
    let next = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("stream must stop promptly after cancellation")
        .unwrap();
    assert_eq!(next.unwrap_err().kind, ProviderErrorKind::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(1));
    server.abort();
}
