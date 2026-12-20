use crate::model::{ChatMessage, TokenUsage, ToolCall, ToolResult};
use crate::permission::{PermissionDecision, PermissionRequest};
use crate::plan::{Plan, PlanDecision};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Explicit lifecycle states for one AUREL turn.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Initializing,
    Discovering,
    Analyzing,
    Planning,
    AwaitingApproval,
    Executing,
    WaitingForTool,
    EvaluatingResult,
    Recovering,
    Verifying,
    Reviewing,
    Completed,
    Failed,
    Cancelled,
}

impl AgentState {
    pub const ALL: [AgentState; 14] = [
        AgentState::Initializing,
        AgentState::Discovering,
        AgentState::Analyzing,
        AgentState::Planning,
        AgentState::AwaitingApproval,
        AgentState::Executing,
        AgentState::WaitingForTool,
        AgentState::EvaluatingResult,
        AgentState::Recovering,
        AgentState::Verifying,
        AgentState::Reviewing,
        AgentState::Completed,
        AgentState::Failed,
        AgentState::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgentState::Initializing => "initializing",
            AgentState::Discovering => "discovering",
            AgentState::Analyzing => "analyzing",
            AgentState::Planning => "planning",
            AgentState::AwaitingApproval => "awaiting_approval",
            AgentState::Executing => "executing",
            AgentState::WaitingForTool => "waiting_for_tool",
            AgentState::EvaluatingResult => "evaluating_result",
            AgentState::Recovering => "recovering",
            AgentState::Verifying => "verifying",
            AgentState::Reviewing => "reviewing",
            AgentState::Completed => "completed",
            AgentState::Failed => "failed",
            AgentState::Cancelled => "cancelled",
        }
    }

    /// Human-readable label for the TUI status line.
    pub fn label(self) -> &'static str {
        match self {
            AgentState::Initializing => "initializing",
            AgentState::Discovering => "discovering models",
            AgentState::Analyzing => "analyzing request",
            AgentState::Planning => "planning",
            AgentState::AwaitingApproval => "awaiting approval",
            AgentState::Executing => "executing",
            AgentState::WaitingForTool => "running tool",
            AgentState::EvaluatingResult => "evaluating result",
            AgentState::Recovering => "recovering",
            AgentState::Verifying => "verifying response",
            AgentState::Reviewing => "reviewing",
            AgentState::Completed => "completed",
            AgentState::Failed => "failed",
            AgentState::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            AgentState::Completed | AgentState::Failed | AgentState::Cancelled
        )
    }

    /// The single source of truth for legal lifecycle transitions.
    ///
    /// Any active state may be cancelled or fail. `Recovering` can retry the
    /// model call directly or return to planning. Verifying and reviewing are
    /// entered only when the harness actually performs those checks.
    pub fn can_transition(self, next: AgentState) -> bool {
        use AgentState::*;
        if self == next || self.is_terminal() {
            return false;
        }
        if next == Cancelled {
            return true;
        }
        matches!(
            (self, next),
            (Initializing, Discovering | Analyzing | Failed)
                | (Discovering, Analyzing | Failed)
                | (Analyzing, Planning | Failed)
                | (Planning, Executing | Failed)
                | (
                    Executing,
                    AwaitingApproval
                        | WaitingForTool
                        | EvaluatingResult
                        | Recovering
                        | Verifying
                        | Reviewing
                        | Failed
                )
                | (
                    AwaitingApproval,
                    Executing | EvaluatingResult | Completed | Failed
                )
                | (WaitingForTool, EvaluatingResult | Recovering | Failed)
                | (
                    EvaluatingResult,
                    Executing | Planning | Recovering | Verifying | Reviewing | Failed
                )
                | (Recovering, Executing | Planning | EvaluatingResult | Failed)
                | (Verifying, Reviewing | Recovering | Failed)
                | (Reviewing, Verifying | Completed | Failed)
        )
    }
}

impl fmt::Display for AgentState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Observable events emitted by the agent loop. The TUI, noninteractive mode
/// and tests consume the same events.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    StateChanged {
        from: AgentState,
        to: AgentState,
    },
    TextDelta {
        delta: String,
    },
    /// Optional short reasoning summary supplied by a provider. Never raw
    /// private chain-of-thought.
    ReasoningDelta {
        delta: String,
    },
    ToolCallRequested {
        call: ToolCall,
    },
    PermissionRequested {
        request: PermissionRequest,
    },
    PermissionDecided {
        tool_call_id: String,
        tool_name: String,
        decision: PermissionDecision,
        source: String,
    },
    ToolStarted {
        tool_call_id: String,
        tool_name: String,
        summary: String,
    },
    ToolResult {
        result: ToolResult,
    },
    /// A structured plan was submitted by the model through the harness.
    PlanProposed {
        plan: Plan,
    },
    /// A plan or one of its steps changed status or content.
    PlanUpdated {
        plan: Plan,
    },
    /// The plan gate reached a decision (user or auto mode).
    PlanDecided {
        decision: PlanDecision,
        source: String,
    },
    Usage {
        provider: String,
        model: String,
        usage: TokenUsage,
    },
    Warning {
        message: String,
    },
}

/// Result of one agent turn. The agent always returns an outcome, including
/// failed and cancelled turns, so partial messages and state are not lost.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RunOutcome {
    pub state: AgentState,
    /// Assistant and tool messages produced in this turn, in order.
    pub messages: Vec<ChatMessage>,
    pub final_text: String,
    pub error: Option<String>,
    pub iterations: u32,
    pub usage: TokenUsage,
}

impl RunOutcome {
    pub fn is_success(&self) -> bool {
        self.state == AgentState::Completed
    }
}
