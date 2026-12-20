use crate::model::{ChatRequest, ModelInfo, TokenUsage, ToolCall};
use async_trait::async_trait;
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::pin::Pin;
use tokio_util::sync::CancellationToken;

/// Classification of provider failures. Callers decide what to do from the
/// class, never by matching error strings.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    Authentication,
    RateLimited,
    NotFound,
    ContextLengthExceeded,
    UnsupportedCapability,
    InvalidRequest,
    Network,
    Timeout,
    Cancelled,
    Protocol,
    Server,
    Configuration,
}

impl ProviderErrorKind {
    /// Whether retrying the same request could succeed.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            ProviderErrorKind::RateLimited
                | ProviderErrorKind::Network
                | ProviderErrorKind::Timeout
                | ProviderErrorKind::Server
        )
    }
}

/// A structured provider failure.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
    #[serde(default)]
    pub status: Option<u16>,
}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            retryable: kind.is_retryable(),
            kind,
            message: message.into(),
            status: None,
        }
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn cancelled() -> Self {
        Self::new(ProviderErrorKind::Cancelled, "request was cancelled")
    }

    /// Turn an HTTP status and response body into a provider error class.
    pub fn from_http(status: u16, body: &str) -> Self {
        let lower = body.to_ascii_lowercase();
        let kind = match status {
            401 | 403 => ProviderErrorKind::Authentication,
            404 => ProviderErrorKind::NotFound,
            429 => ProviderErrorKind::RateLimited,
            408 | 504 => ProviderErrorKind::Timeout,
            400 | 422 => {
                if lower.contains("context length")
                    || lower.contains("context_length")
                    || lower.contains("too many tokens")
                    || lower.contains("maximum context")
                    || lower.contains("token limit")
                {
                    ProviderErrorKind::ContextLengthExceeded
                } else {
                    ProviderErrorKind::InvalidRequest
                }
            }
            500..=599 => ProviderErrorKind::Server,
            _ => ProviderErrorKind::InvalidRequest,
        };
        let message = if body.trim().is_empty() {
            format!("provider returned HTTP {status}")
        } else {
            let clipped: String = body.trim().chars().take(800).collect();
            format!("HTTP {status}: {clipped}")
        };
        let mut err = Self::new(kind, message).with_status(status);
        err.retryable = kind.is_retryable();
        err
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for ProviderError {}

/// Events a provider stream can emit. Tool calls are emitted complete; the
/// adapter owns the wire-level assembly of partial argument deltas.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum StreamEvent {
    TextDelta(String),
    /// A short provider-supplied reasoning summary. Raw chain-of-thought is
    /// never requested or rendered.
    ReasoningSummary(String),
    ToolCall(ToolCall),
    Usage(TokenUsage),
    Done(crate::model::FinishReason),
}

pub type ProviderStream =
    Pin<Box<dyn Stream<Item = Result<StreamEvent, ProviderError>> + Send + 'static>>;

/// Contract every model provider implements.
///
/// Implementations must:
/// - report only capabilities they can verify;
/// - return structured error classes;
/// - stop work when `cancel` fires;
/// - never fall back to another provider or model.
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn display_name(&self) -> &str;

    /// Discover models and what each model can do.
    async fn discover_models(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError>;

    /// Start a streaming chat completion. Cancellation applies both while
    /// waiting for response headers and while reading the stream.
    async fn stream_chat(
        &self,
        request: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError>;
}
