//! Model providers for AUREL.
//!
//! Phase 2 implements three `Provider`s: a real Ollama adapter, a real
//! OpenAI-compatible adapter (also used for OpenAI), and a scripted mock used
//! only by tests. The registry never silently switches providers.

pub mod http;
pub mod mock;
pub mod ollama;
pub mod openai;
pub mod registry;

pub use mock::{MockProvider, MockTurn};
pub use ollama::OllamaProvider;
pub use openai::{OpenAiConfig, OpenAiProvider};
pub use registry::{ProviderAvailability, ProviderRegistry, ProviderStatus};

/// Create the shared HTTP client. There is no whole-request timeout because
/// streaming responses stay open; connect and response-header timeouts apply.
pub(crate) fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .user_agent(concat!("aurel/", env!("CARGO_PKG_VERSION")))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}
