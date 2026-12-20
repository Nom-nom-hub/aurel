//! Shared contracts for every AUREL crate.
//!
//! This crate has no dependency on other AUREL crates. It defines the language
//! that providers, the agent runtime, storage, tools and the CLI speak.

pub mod agent;
pub mod model;
pub mod permission;
pub mod plan;
pub mod provider;

pub use agent::{AgentEvent, AgentState, RunOutcome};
pub use model::{
    ChatMessage, ChatRequest, FinishReason, ModelCapabilities, ModelInfo, Role, TokenUsage,
    ToolCall, ToolDefinition, ToolResult,
};
pub use permission::{
    DefaultPolicy, ExecutionMode, PermissionClass, PermissionDecision, PermissionRequest,
};
pub use plan::{Plan, PlanDecision, PlanStatus, PlanStep, PlanStepStatus};
pub use provider::{Provider, ProviderError, ProviderErrorKind, ProviderStream, StreamEvent};

/// Version of the internal protocol. Bump it when persisted or streamed shapes
/// change in a way that older readers cannot understand.
pub const PROTOCOL_VERSION: u32 = 1;
