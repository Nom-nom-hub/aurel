//! Scripted in-process provider for deterministic tests.
//!
//! The mock never invents a reply when its queue is empty: it returns a
//! protocol error. Tests queue exactly the chunks, tool calls, usage, errors or
//! hangs they want to exercise.

use async_trait::async_trait;
use aurel_protocol::{
    ChatRequest, FinishReason, ModelCapabilities, ModelInfo, Provider, ProviderError,
    ProviderErrorKind, ProviderStream, StreamEvent, TokenUsage, ToolCall,
};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct MockTurn {
    pub chunks: Vec<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: TokenUsage,
    pub finish: Option<FinishReason>,
    /// Fail before returning a response stream.
    pub error_before: Option<ProviderError>,
    /// Fail after yielding this many text chunks.
    pub error_after_chunks: Option<(usize, ProviderError)>,
    /// Hang forever after yielding this many text chunks (until cancelled).
    pub hang_after_chunks: Option<usize>,
    pub chunk_delay: Duration,
}

impl Default for MockTurn {
    fn default() -> Self {
        Self {
            chunks: Vec::new(),
            tool_calls: Vec::new(),
            usage: TokenUsage::default(),
            finish: None,
            error_before: None,
            error_after_chunks: None,
            hang_after_chunks: None,
            chunk_delay: Duration::ZERO,
        }
    }
}

impl MockTurn {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            chunks: vec![text.into()],
            ..Self::default()
        }
    }

    pub fn chunks<I, S>(chunks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            chunks: chunks.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    pub fn tool_calls(calls: Vec<ToolCall>) -> Self {
        Self {
            tool_calls: calls,
            ..Self::default()
        }
    }

    pub fn with_tool_calls(mut self, calls: Vec<ToolCall>) -> Self {
        self.tool_calls = calls;
        self
    }

    pub fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = usage;
        self
    }

    pub fn with_finish(mut self, finish: FinishReason) -> Self {
        self.finish = Some(finish);
        self
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.chunk_delay = delay;
        self
    }

    pub fn fail_before(mut self, error: ProviderError) -> Self {
        self.error_before = Some(error);
        self
    }

    pub fn fail_after_chunks(mut self, chunks: usize, error: ProviderError) -> Self {
        self.error_after_chunks = Some((chunks, error));
        self
    }

    pub fn hang_after_chunks(mut self, chunks: usize) -> Self {
        self.hang_after_chunks = Some(chunks);
        self
    }
}

pub struct MockProvider {
    id: String,
    display: String,
    models: Mutex<Vec<ModelInfo>>,
    turns: Mutex<VecDeque<MockTurn>>,
    requests: Mutex<Vec<ChatRequest>>,
    discover_error: Mutex<Option<ProviderError>>,
    discover_delay: Mutex<Option<Duration>>,
    discover_calls: AtomicUsize,
}

impl MockProvider {
    pub fn new(id: impl Into<String>, models: Vec<ModelInfo>) -> Self {
        let id = id.into();
        Self {
            display: format!("Mock ({id})"),
            id,
            models: Mutex::new(models),
            turns: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            discover_error: Mutex::new(None),
            discover_delay: Mutex::new(None),
            discover_calls: AtomicUsize::new(0),
        }
    }

    /// A provider with one fully capable model, `mock-model`, 8192-token
    /// context window.
    pub fn single_model() -> Self {
        Self::new(
            "mock",
            vec![ModelInfo::new(
                "mock-model",
                "mock",
                ModelCapabilities {
                    streaming: true,
                    tool_calls: true,
                    usage_reporting: true,
                    context_window: Some(8192),
                    max_output_tokens: None,
                },
            )],
        )
    }

    pub fn queue(&self, turn: MockTurn) {
        self.turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(turn);
    }

    pub fn queue_text(&self, text: &str) {
        self.queue(MockTurn::text(text));
    }

    pub fn queue_tool_calls(&self, calls: Vec<ToolCall>) {
        self.queue(MockTurn::tool_calls(calls));
    }

    pub fn queue_error(&self, error: ProviderError) {
        self.queue(MockTurn::default().fail_before(error));
    }

    pub fn queue_hang(&self) {
        self.queue(MockTurn::default().hang_after_chunks(0));
    }

    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub fn discover_calls(&self) -> usize {
        self.discover_calls.load(Ordering::SeqCst)
    }

    pub fn set_discover_error(&self, error: Option<ProviderError>) {
        *self
            .discover_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = error;
    }

    pub fn set_discover_delay(&self, delay: Option<Duration>) {
        *self
            .discover_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = delay;
    }

    pub fn pending_turns(&self) -> usize {
        self.turns.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}

#[async_trait]
impl Provider for MockProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn display_name(&self) -> &str {
        &self.display
    }

    async fn discover_models(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        self.discover_calls.fetch_add(1, Ordering::SeqCst);
        let delay = *self
            .discover_delay
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(delay) = delay.filter(|d| !d.is_zero()) {
            tokio::select! {
                _ = cancel.cancelled() => return Err(ProviderError::cancelled()),
                _ = tokio::time::sleep(delay) => {}
            }
        }
        if cancel.is_cancelled() {
            return Err(ProviderError::cancelled());
        }
        if let Some(error) = self
            .discover_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(error);
        }
        Ok(self
            .models
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone())
    }

    async fn stream_chat(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(request);
        let turn = self
            .turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| {
                ProviderError::new(
                    ProviderErrorKind::Protocol,
                    "mock provider has no queued turn; tests must queue every response",
                )
            })?;
        if let Some(error) = turn.error_before.clone() {
            return Err(error);
        }
        if cancel.is_cancelled() {
            return Err(ProviderError::cancelled());
        }

        let MockTurn {
            chunks,
            tool_calls,
            usage,
            finish,
            error_before: _,
            error_after_chunks,
            hang_after_chunks,
            chunk_delay,
        } = turn;

        let stream = async_stream::try_stream! {
            let chunk_count = chunks.len();
            for (index, chunk) in chunks.into_iter().enumerate() {
                if hang_after_chunks == Some(index) {
                    cancel.cancelled().await;
                    Err(ProviderError::cancelled())?;
                }
                if let Some((after, error)) = &error_after_chunks {
                    if *after == index {
                        Err(error.clone())?;
                    }
                }
                if !chunk_delay.is_zero() {
                    let mut interrupted = false;
                    tokio::select! {
                        _ = cancel.cancelled() => { interrupted = true; }
                        _ = tokio::time::sleep(chunk_delay) => {}
                    }
                    if interrupted {
                        Err(ProviderError::cancelled())?;
                    }
                }
                if cancel.is_cancelled() {
                    Err(ProviderError::cancelled())?;
                }
                yield StreamEvent::TextDelta(chunk);
            }
            if let Some((after, error)) = &error_after_chunks {
                if *after >= chunk_count {
                    Err(error.clone())?;
                }
            }
            if hang_after_chunks == Some(chunk_count) {
                cancel.cancelled().await;
                Err(ProviderError::cancelled())?;
            }
            let had_tool_calls = !tool_calls.is_empty();
            for call in tool_calls {
                yield StreamEvent::ToolCall(call);
            }
            if !usage.is_empty() {
                yield StreamEvent::Usage(usage);
            }
            let reason = finish.unwrap_or(if had_tool_calls {
                FinishReason::ToolCalls
            } else {
                FinishReason::Stop
            });
            yield StreamEvent::Done(reason);
        };
        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn empty_queue_is_an_error_not_a_fake_reply() {
        let provider = MockProvider::single_model();
        let request = ChatRequest {
            model: "mock-model".into(),
            system: None,
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_tokens: None,
        };
        let err = match provider
            .stream_chat(request, CancellationToken::new())
            .await
        {
            Ok(_) => panic!("empty queue must fail"),
            Err(err) => err,
        };
        assert_eq!(err.kind, ProviderErrorKind::Protocol);
    }

    #[tokio::test]
    async fn queued_turn_streams_and_records_request() {
        let provider = MockProvider::single_model();
        provider.queue(MockTurn::chunks(["a", "b"]).with_usage(TokenUsage::new(Some(2), Some(1))));
        let request = ChatRequest {
            model: "mock-model".into(),
            system: Some("s".into()),
            messages: vec![],
            tools: vec![],
            temperature: None,
            max_tokens: None,
        };
        let mut stream = provider
            .stream_chat(request, CancellationToken::new())
            .await
            .unwrap();
        let mut events = Vec::new();
        while let Some(item) = stream.next().await {
            events.push(item.unwrap());
        }
        assert_eq!(events[0], StreamEvent::TextDelta("a".into()));
        assert_eq!(events[1], StreamEvent::TextDelta("b".into()));
        assert_eq!(
            events[2],
            StreamEvent::Usage(TokenUsage::new(Some(2), Some(1)))
        );
        assert_eq!(events[3], StreamEvent::Done(FinishReason::Stop));
        assert_eq!(provider.request_count(), 1);
        assert_eq!(provider.requests()[0].system.as_deref(), Some("s"));
    }
}
