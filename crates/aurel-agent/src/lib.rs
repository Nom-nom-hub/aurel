//! The AUREL agent loop.
//!
//! One `Agent::run` call executes one conversational turn. The loop is a
//! strict, observable state machine: it checks model capabilities, budgets
//! context, streams provider events, asks for permission before tools, runs
//! tools with timeout and cancellation, feeds untrusted results back to the
//! model, retries only safe failures, and persists evidence at every step.

pub mod approval;
mod journal;

pub use approval::{
    ApprovalHandler, ApprovalPrompt, AutoApprove, ChannelApprovalHandler,
    ChannelPlanApprovalHandler, FixedApproval, FixedPlanApproval, NonInteractiveApproval,
    NonInteractivePlanApproval, PlanApprovalHandler, PlanApprovalPrompt,
};

use aurel_permissions::{PermissionCheck, PermissionEngine};
use aurel_protocol::{
    AgentEvent, AgentState, ChatMessage, ChatRequest, ExecutionMode, FinishReason, ModelInfo,
    PermissionClass, PermissionDecision, Plan, PlanDecision, PlanStatus, PlanStep, PlanStepStatus,
    Provider, ProviderError, ProviderErrorKind, Role, StreamEvent, TokenUsage, ToolCall,
    ToolDefinition, ToolResult,
};
use aurel_storage::Storage;
use aurel_tools::{ToolContext, ToolError, ToolOutput, ToolRegistry};
use futures_util::StreamExt;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Hard limits for one turn. Built from `AppConfig` by the runtime.
#[derive(Clone, Debug)]
pub struct AgentLimits {
    pub max_iterations: u32,
    pub max_output_bytes: usize,
    pub tool_timeout: Duration,
    pub max_retries: u32,
    pub retry_backoff: Duration,
    /// Optional ceiling on provider-reported tokens for one turn. When the
    /// provider reports no usage, the limit cannot be enforced and AUREL warns.
    pub max_total_tokens: Option<u64>,
    pub max_context_ratio: f64,
    /// Enables response checks in the `Verifying` state. When false the loop
    /// goes from `Executing` to `Reviewing` directly.
    pub verification_enabled: bool,
}

impl Default for AgentLimits {
    fn default() -> Self {
        Self {
            max_iterations: 12,
            max_output_bytes: 65_536,
            tool_timeout: Duration::from_secs(120),
            max_retries: 2,
            retry_backoff: Duration::from_millis(250),
            max_total_tokens: None,
            max_context_ratio: 0.75,
            verification_enabled: true,
        }
    }
}

/// Builder for an `Agent`. Dependencies are explicit so the loop is easy to
/// test with mock providers, custom tools and ephemeral storage.
pub struct AgentBuilder {
    provider: Arc<dyn Provider>,
    model_id: String,
    session_id: String,
    project_root: PathBuf,
    system_prompt: String,
    tools: ToolRegistry,
    permissions: Arc<tokio::sync::Mutex<PermissionEngine>>,
    approval: Arc<dyn ApprovalHandler>,
    plan_approval: Arc<dyn PlanApprovalHandler>,
    storage: Arc<Storage>,
    events: mpsc::UnboundedSender<AgentEvent>,
    limits: AgentLimits,
    cancel: CancellationToken,
}

impl AgentBuilder {
    pub fn new(
        provider: Arc<dyn Provider>,
        model_id: impl Into<String>,
        session_id: impl Into<String>,
        project_root: impl Into<PathBuf>,
        storage: Arc<Storage>,
        events: mpsc::UnboundedSender<AgentEvent>,
    ) -> Self {
        let permissions = PermissionEngine::new(
            aurel_protocol::ExecutionMode::Approval,
            aurel_protocol::DefaultPolicy::Deny,
            false,
            [],
            [],
        );
        Self {
            provider,
            model_id: model_id.into(),
            session_id: session_id.into(),
            project_root: project_root.into(),
            system_prompt: String::new(),
            tools: ToolRegistry::with_builtin_tools(),
            permissions: Arc::new(tokio::sync::Mutex::new(permissions)),
            approval: Arc::new(NonInteractiveApproval),
            plan_approval: Arc::new(NonInteractivePlanApproval),
            storage,
            events,
            limits: AgentLimits::default(),
            cancel: CancellationToken::new(),
        }
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    pub fn tools(mut self, tools: ToolRegistry) -> Self {
        self.tools = tools;
        self
    }

    pub fn permissions(mut self, permissions: Arc<tokio::sync::Mutex<PermissionEngine>>) -> Self {
        self.permissions = permissions;
        self
    }

    pub fn approval(mut self, approval: Arc<dyn ApprovalHandler>) -> Self {
        self.approval = approval;
        self
    }

    pub fn plan_approval(mut self, plan_approval: Arc<dyn PlanApprovalHandler>) -> Self {
        self.plan_approval = plan_approval;
        self
    }

    pub fn limits(mut self, limits: AgentLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn build(self) -> Agent {
        Agent { inner: self }
    }
}

/// A configured agent, ready to run one turn.
pub struct Agent {
    inner: AgentBuilder,
}

impl Agent {
    /// Run one turn. `conversation` must include the new user message as its
    /// last entry. The returned outcome always describes the terminal state;
    /// failed and cancelled turns carry partial messages and an explanation.
    pub async fn run(self, conversation: Vec<ChatMessage>) -> aurel_protocol::RunOutcome {
        let AgentBuilder {
            provider,
            model_id,
            session_id,
            project_root,
            system_prompt,
            tools,
            permissions,
            approval,
            plan_approval,
            storage,
            events,
            limits,
            cancel,
        } = self.inner;
        let project_root = std::fs::canonicalize(&project_root).unwrap_or(project_root);
        let runner = Runner {
            provider,
            model_id,
            session_id,
            project_root,
            system_prompt,
            tools,
            permissions,
            approval,
            plan_approval,
            storage,
            events,
            limits,
            cancel,
            state: AgentState::Initializing,
            working: Vec::new(),
            produced: Vec::new(),
            usage: TokenUsage::default(),
            iterations: 0,
            final_text: String::new(),
            token_limit_warned: false,
            current_plan: None,
            consecutive_tool_failures: 0,
            budget_pruned_warned: false,
        };
        runner.execute(conversation).await
    }
}

struct ModelResponse {
    text: String,
    tool_calls: Vec<ToolCall>,
    finish_reason: FinishReason,
}

enum CallOutcome {
    Ok(ModelResponse),
    Cancelled { partial_text: String },
    Failed { partial_text: String, error: String },
}

enum ControlOutcome {
    Continue(ToolResult),
    Stop {
        result: ToolResult,
        final_text: String,
    },
    Cancelled,
}

enum RetryAction {
    Retry,
    Cancelled,
    Failed(String),
}

struct Runner {
    provider: Arc<dyn Provider>,
    model_id: String,
    session_id: String,
    project_root: PathBuf,
    system_prompt: String,
    tools: ToolRegistry,
    permissions: Arc<tokio::sync::Mutex<PermissionEngine>>,
    approval: Arc<dyn ApprovalHandler>,
    plan_approval: Arc<dyn PlanApprovalHandler>,
    storage: Arc<Storage>,
    events: mpsc::UnboundedSender<AgentEvent>,
    limits: AgentLimits,
    cancel: CancellationToken,
    state: AgentState,
    working: Vec<ChatMessage>,
    produced: Vec<ChatMessage>,
    usage: TokenUsage,
    iterations: u32,
    final_text: String,
    token_limit_warned: bool,
    current_plan: Option<(i64, Plan)>,
    consecutive_tool_failures: u32,
    budget_pruned_warned: bool,
}

impl Runner {
    fn emit(&self, event: AgentEvent) {
        let _ = self.events.send(event);
    }

    fn warn(&self, message: String) {
        tracing::warn!("{message}");
        self.emit(AgentEvent::Warning { message });
    }

    fn record_state(&self, state: AgentState, previous: Option<AgentState>, iteration: u32) {
        if let Err(err) =
            self.storage
                .record_agent_state(&self.session_id, state, previous, iteration)
        {
            self.warn(format!("Could not persist agent state: {err}"));
        }
    }

    fn begin(&mut self) {
        self.state = AgentState::Initializing;
        self.record_state(AgentState::Initializing, None, 0);
    }

    fn transition(&mut self, to: AgentState) -> Result<(), String> {
        let from = self.state;
        if !from.can_transition(to) {
            return Err(format!(
                "internal state machine error: illegal transition '{from}' to '{to}'"
            ));
        }
        self.state = to;
        tracing::debug!(session = %self.session_id, from = %from, to = %to, iteration = self.iterations, "agent state");
        self.record_state(to, Some(from), self.iterations);
        self.emit(AgentEvent::StateChanged { from, to });
        Ok(())
    }

    fn outcome(&self, error: Option<String>) -> aurel_protocol::RunOutcome {
        aurel_protocol::RunOutcome {
            state: self.state,
            messages: self.produced.clone(),
            final_text: self.final_text.clone(),
            error,
            iterations: self.iterations,
            usage: self.usage,
        }
    }

    fn failed(&mut self, message: String) -> aurel_protocol::RunOutcome {
        if !self.state.is_terminal() {
            let _ = self.transition(AgentState::Failed);
        }
        self.outcome(Some(message))
    }

    fn cancelled(&mut self) -> aurel_protocol::RunOutcome {
        if !self.state.is_terminal() {
            let _ = self.transition(AgentState::Cancelled);
        }
        self.outcome(None)
    }

    fn append_assistant(&mut self, text: &str, calls: &[ToolCall]) {
        let message = if calls.is_empty() {
            ChatMessage::assistant(text)
        } else {
            ChatMessage::assistant_tool_calls(text, calls.to_vec())
        };
        self.working.push(message.clone());
        self.produced.push(message);
        self.final_text = text.to_string();
    }

    fn append_partial_assistant(&mut self, text: &str) {
        if !text.is_empty() {
            self.append_assistant(text, &[]);
        }
    }

    fn append_tool_message(&mut self, call: &ToolCall, content: &str) {
        let message = ChatMessage::tool_result(call.id.clone(), call.name.clone(), content);
        self.working.push(message.clone());
        self.produced.push(message);
    }

    fn persist_tool_call(&self, call: &ToolCall) {
        if let Err(err) = self.storage.record_tool_call(&self.session_id, call) {
            self.warn(format!("Could not persist tool call: {err}"));
        }
    }

    fn update_tool_status(&self, id: &str, status: &str) {
        if let Err(err) = self.storage.update_tool_call_status(id, status) {
            self.warn(format!("Could not persist tool status: {err}"));
        }
    }

    fn persist_tool_result(&self, result: &ToolResult) {
        if let Err(err) = self.storage.record_tool_result(&self.session_id, result) {
            self.warn(format!("Could not persist tool result: {err}"));
        }
    }

    fn deliver_tool_result(&mut self, call: &ToolCall, result: ToolResult) {
        self.persist_tool_result(&result);
        self.emit(AgentEvent::ToolResult {
            result: result.clone(),
        });
        self.append_tool_message(call, &result.content);
    }

    fn record_permission_decision(
        &self,
        call: &ToolCall,
        request: &aurel_protocol::PermissionRequest,
        decision: PermissionDecision,
        source: &str,
    ) {
        if let Err(err) = self.storage.record_permission_decision(
            &self.session_id,
            &call.id,
            &call.name,
            &request.permissions,
            decision,
            source,
        ) {
            self.warn(format!("Could not persist permission decision: {err}"));
        }
    }

    /// Check the estimated request size against the provider-reported context
    /// window. When no window was reported, no token check is invented.
    fn check_budget(&self, model: &ModelInfo, tool_defs: &[ToolDefinition]) -> Result<(), String> {
        let Some(window) = model.capabilities.context_window else {
            return Ok(());
        };
        let budget = ((window as f64) * self.limits.max_context_ratio)
            .floor()
            .max(1.0) as u64;
        let estimate = estimate_request_tokens(&self.system_prompt, &self.working, tool_defs);
        if estimate > budget {
            return Err(format!(
                "Context budget exceeded: estimated {estimate} tokens for the next request, above the active budget of {budget} tokens ({:.0}% of the {window}-token context window). Shorten the request or start a new session.",
                self.limits.max_context_ratio * 100.0
            ));
        }
        Ok(())
    }

    /// Keep the working transcript within the real context window when one is
    /// known. Older tool outputs are replaced first, then the oldest complete
    /// message groups. The latest user message, the current plan (in the
    /// system prompt) and tool-call/result pairing are always preserved.
    fn prune_working_to_budget(&mut self, model: &ModelInfo, tool_defs: &[ToolDefinition]) {
        let Some(window) = model.capabilities.context_window else {
            return;
        };
        let budget = ((window as f64) * self.limits.max_context_ratio)
            .floor()
            .max(1.0) as u64;
        if estimate_request_tokens(&self.system_prompt, &self.working, tool_defs) <= budget {
            return;
        }
        let mut changed = false;
        for index in 0..self.working.len() {
            if estimate_request_tokens(&self.system_prompt, &self.working, tool_defs) <= budget {
                break;
            }
            let message = &mut self.working[index];
            if message.role != Role::Tool
                || message
                    .content
                    .starts_with("[tool output omitted to fit context budget")
                || message.content.len() <= 64
            {
                continue;
            }
            let original = message.content.len();
            message.content = format!(
                "[tool output omitted to fit context budget; {original} bytes; call the tool again if needed]"
            );
            changed = true;
        }
        loop {
            if estimate_request_tokens(&self.system_prompt, &self.working, tool_defs) <= budget {
                break;
            }
            let Some(user_index) = self.working.iter().rposition(|m| m.role == Role::User) else {
                break;
            };
            if user_index == 0 {
                break;
            }
            let mut end = 1usize;
            let first = &self.working[0];
            let drops_tool_group = (first.role == Role::Assistant && !first.tool_calls.is_empty())
                || first.role == Role::Tool;
            if drops_tool_group {
                while end < self.working.len() && self.working[end].role == Role::Tool {
                    end += 1;
                }
            }
            if end > user_index {
                break;
            }
            self.working.drain(0..end);
            changed = true;
        }
        if changed && !self.budget_pruned_warned {
            self.budget_pruned_warned = true;
            self.warn(format!(
                "Context budget reached; older conversation and tool output were trimmed to fit the active budget of {budget} tokens."
            ));
        }
    }

    fn persist_current_plan(&mut self) -> Result<(), String> {
        let Some((id, plan)) = self.current_plan.as_ref() else {
            return Err("no active plan".into());
        };
        self.storage
            .update_plan(*id, plan)
            .map_err(|err| format!("could not persist plan: {err}"))
    }

    /// Finish a turn cleanly from EvaluatingResult after a plan gate stopped
    /// execution (edit or reject). Produces an assistant message and runs the
    /// normal verifying/reviewing transitions.
    fn finish_completed(&mut self) -> aurel_protocol::RunOutcome {
        if self.state == AgentState::AwaitingApproval || self.state == AgentState::Executing {
            if let Err(msg) = self.transition(AgentState::EvaluatingResult) {
                return self.failed(msg);
            }
        }
        if self.limits.verification_enabled {
            if self.state == AgentState::EvaluatingResult {
                if let Err(msg) = self.transition(AgentState::Verifying) {
                    return self.failed(msg);
                }
            }
            if self.state == AgentState::Verifying {
                if let Err(msg) = self.transition(AgentState::Reviewing) {
                    return self.failed(msg);
                }
            }
        } else if self.state == AgentState::EvaluatingResult {
            if let Err(msg) = self.transition(AgentState::Reviewing) {
                return self.failed(msg);
            }
        }
        if self.state == AgentState::Reviewing {
            if self.cancel.is_cancelled() {
                return self.cancelled();
            }
            if let Err(msg) = self.transition(AgentState::Completed) {
                return self.failed(msg);
            }
        }
        self.outcome(None)
    }

    /// Persist a plan and return the row id.
    fn save_new_plan(&mut self, plan: Plan) -> Result<i64, String> {
        let id = self
            .storage
            .save_plan(&self.session_id, &plan)
            .map_err(|err| format!("could not persist plan: {err}"))?;
        self.current_plan = Some((id, plan));
        Ok(id)
    }

    /// Apply a tool result's effect on the repair budget. Transitions to
    /// EvaluatingResult, then either Recovering (bounded repair) or returns a
    /// clear Failed outcome when consecutive tool failures hit the limit.
    fn after_tool_result(
        &mut self,
        is_error: bool,
        error_text: &str,
    ) -> Option<aurel_protocol::RunOutcome> {
        if let Err(msg) = self.transition(AgentState::EvaluatingResult) {
            return Some(self.failed(msg));
        }
        if !is_error {
            self.consecutive_tool_failures = 0;
            return None;
        }
        self.consecutive_tool_failures = self.consecutive_tool_failures.saturating_add(1);
        let limit = self.limits.max_retries.saturating_add(1).max(1);
        if self.consecutive_tool_failures >= limit {
            let detail: String = error_text.chars().take(500).collect();
            return Some(self.failed(format!(
                "Stopping after {} consecutive tool failures (repair limit {}). Last error: {detail}",
                self.consecutive_tool_failures, limit
            )));
        }
        self.warn(format!(
            "Tool failed ({}/{} repair attempts used). Entering recovery so the model can repair the call.",
            self.consecutive_tool_failures, limit
        ));
        if let Err(msg) = self.transition(AgentState::Recovering) {
            return Some(self.failed(msg));
        }
        None
    }

    /// Handle submit_plan / update_plan_step control calls. These never touch
    /// workspace files; they persist plan structure and drive the plan gate.
    async fn handle_control_tool(&mut self, call: &ToolCall, args: &Value) -> ControlOutcome {
        match call.name.as_str() {
            "submit_plan" => self.handle_submit_plan(call, args).await,
            "update_plan_step" => self.handle_update_plan_step(call, args),
            other => ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                format!("Unknown control tool '{other}'."),
            )),
        }
    }

    async fn handle_submit_plan(&mut self, call: &ToolCall, args: &Value) -> ControlOutcome {
        let mut plan = match parse_submit_plan(args) {
            Ok(plan) => plan,
            Err(err) => {
                return ControlOutcome::Continue(ToolResult::error(
                    call.id.clone(),
                    call.name.clone(),
                    format!("Plan was not accepted: {err}"),
                ));
            }
        };
        if let Err(err) = self.save_new_plan(plan.clone()) {
            return ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                err,
            ));
        }
        self.emit(AgentEvent::PlanProposed { plan: plan.clone() });
        let mode = { self.permissions.lock().await.mode() };
        if mode == ExecutionMode::Plan {
            if let Err(msg) = self.transition(AgentState::AwaitingApproval) {
                return ControlOutcome::Continue(ToolResult::error(
                    call.id.clone(),
                    call.name.clone(),
                    msg,
                ));
            }
            let decision = tokio::select! {
                _ = self.cancel.cancelled() => return ControlOutcome::Cancelled,
                decision = self.plan_approval.decide(plan.clone()) => decision,
            };
            if self.cancel.is_cancelled() {
                return ControlOutcome::Cancelled;
            }
            match decision {
                PlanDecision::Approve => {
                    plan.status = PlanStatus::Approved;
                    if let Some((_, current)) = self.current_plan.as_mut() {
                        *current = plan.clone();
                    }
                    if let Err(err) = self.persist_current_plan() {
                        return ControlOutcome::Continue(ToolResult::error(
                            call.id.clone(),
                            call.name.clone(),
                            err,
                        ));
                    }
                    self.emit(AgentEvent::PlanDecided {
                        decision,
                        source: "user".into(),
                    });
                    self.emit(AgentEvent::PlanUpdated { plan: plan.clone() });
                    {
                        let mut engine = self.permissions.lock().await;
                        engine.set_mode(ExecutionMode::Approval);
                    }
                    if let Err(msg) = self.transition(AgentState::Executing) {
                        return ControlOutcome::Continue(ToolResult::error(
                            call.id.clone(),
                            call.name.clone(),
                            msg,
                        ));
                    }
                    let steps = plan.steps.len();
                    ControlOutcome::Continue(ToolResult::success(
                        call.id.clone(),
                        call.name.clone(),
                        format!(
                            "Plan approved. Execute the {steps} step(s) in order. Call update_plan_step after each step. Mutating tools still go through the permission gate."
                        ),
                    ))
                }
                PlanDecision::Edit => {
                    plan.status = PlanStatus::Draft;
                    if let Some((_, current)) = self.current_plan.as_mut() {
                        *current = plan.clone();
                    }
                    let _ = self.persist_current_plan();
                    self.emit(AgentEvent::PlanDecided {
                        decision,
                        source: "user".into(),
                    });
                    self.emit(AgentEvent::PlanUpdated { plan: plan.clone() });
                    ControlOutcome::Stop {
                        result: ToolResult::success(
                            call.id.clone(),
                            call.name.clone(),
                            "Plan edit requested. No changes were made.",
                        ),
                        final_text: "Plan edit requested. No changes were made. Describe the changes you want.".into(),
                    }
                }
                PlanDecision::Reject => {
                    plan.status = PlanStatus::Rejected;
                    if let Some((_, current)) = self.current_plan.as_mut() {
                        *current = plan.clone();
                    }
                    let _ = self.persist_current_plan();
                    self.emit(AgentEvent::PlanDecided {
                        decision,
                        source: "user".into(),
                    });
                    self.emit(AgentEvent::PlanUpdated { plan: plan.clone() });
                    ControlOutcome::Stop {
                        result: ToolResult::success(
                            call.id.clone(),
                            call.name.clone(),
                            "Plan rejected. No changes were made.",
                        ),
                        final_text: "Plan rejected. No changes were made.".into(),
                    }
                }
            }
        } else {
            plan.status = PlanStatus::Approved;
            if let Some((_, current)) = self.current_plan.as_mut() {
                *current = plan.clone();
            }
            if let Err(err) = self.persist_current_plan() {
                return ControlOutcome::Continue(ToolResult::error(
                    call.id.clone(),
                    call.name.clone(),
                    err,
                ));
            }
            let source = if mode == ExecutionMode::Auto {
                "auto"
            } else {
                "approval_mode"
            };
            self.emit(AgentEvent::PlanDecided {
                decision: PlanDecision::Approve,
                source: source.into(),
            });
            self.emit(AgentEvent::PlanUpdated { plan: plan.clone() });
            ControlOutcome::Continue(ToolResult::success(
                call.id.clone(),
                call.name.clone(),
                format!(
                    "Plan recorded and approved. Execute the {} step(s) in order and call update_plan_step after each step. Every mutating tool still goes through the permission gate.",
                    plan.steps.len()
                ),
            ))
        }
    }

    fn handle_update_plan_step(&mut self, call: &ToolCall, args: &Value) -> ControlOutcome {
        let (step_number, new_status, note) = match parse_update_plan_step(args) {
            Ok(parsed) => parsed,
            Err(err) => {
                return ControlOutcome::Continue(ToolResult::error(
                    call.id.clone(),
                    call.name.clone(),
                    err,
                ));
            }
        };
        if self.current_plan.is_none() {
            if let Ok(Some(stored)) = self.storage.latest_plan(&self.session_id) {
                self.current_plan = Some((stored.id, stored.plan));
            }
        }
        let Some((plan_id, mut plan)) = self.current_plan.clone() else {
            return ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                "No active plan exists. Call submit_plan first.",
            ));
        };
        if !matches!(plan.status, PlanStatus::Approved | PlanStatus::InProgress) {
            return ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                format!(
                    "Plan status is '{}'; approve or submit the plan before updating steps.",
                    plan.status
                ),
            ));
        }
        let index = step_number - 1;
        if index >= plan.steps.len() {
            return ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                format!(
                    "Step {step_number} does not exist; the plan has {} step(s).",
                    plan.steps.len()
                ),
            ));
        }
        if let Some(previous) = plan.steps[..index]
            .iter()
            .position(|s| !matches!(s.status, PlanStepStatus::Done | PlanStepStatus::Skipped))
        {
            return ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                format!(
                    "Step {} must be completed or skipped before step {step_number} can change.",
                    previous + 1
                ),
            ));
        }
        let current = plan.steps[index].status;
        if matches!(current, PlanStepStatus::Done | PlanStepStatus::Skipped) {
            return ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                format!(
                    "Step {step_number} is already '{}' and cannot change again.",
                    current
                ),
            ));
        }
        plan.steps[index].status = new_status;
        if plan.status == PlanStatus::Approved {
            plan.status = PlanStatus::InProgress;
        }
        if plan.all_steps_terminal() {
            plan.status = if plan
                .steps
                .iter()
                .any(|s| s.status == PlanStepStatus::Failed)
            {
                PlanStatus::Failed
            } else {
                PlanStatus::Completed
            };
        }
        let step_title = plan.steps[index].title.clone();
        let updated = plan.clone();
        self.current_plan = Some((plan_id, updated.clone()));
        if let Err(err) = self.persist_current_plan() {
            return ControlOutcome::Continue(ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                err,
            ));
        }
        self.emit(AgentEvent::PlanUpdated { plan: updated });
        let mut message = format!("Step {step_number} ({step_title}) marked {new_status}.");
        if new_status == PlanStepStatus::Done {
            let checkpoint_note = if note.trim().is_empty() {
                format!("Step {step_number} done: {step_title}")
            } else {
                note.trim().to_string()
            };
            match self.storage.record_checkpoint(
                &self.session_id,
                plan_id,
                step_number as u32,
                &checkpoint_note,
            ) {
                Ok(_) => message.push_str(" Checkpoint recorded."),
                Err(err) => {
                    message.push_str(&format!(" Warning: checkpoint was not saved: {err}"));
                    self.warn(format!("Could not persist checkpoint: {err}"));
                }
            }
        }
        ControlOutcome::Continue(ToolResult::success(
            call.id.clone(),
            call.name.clone(),
            message,
        ))
    }

    fn finish_plan_stop(
        &mut self,
        call: &ToolCall,
        result: ToolResult,
        remaining: &[ToolCall],
        final_text: String,
    ) -> aurel_protocol::RunOutcome {
        self.persist_tool_result(&result);
        self.emit(AgentEvent::ToolResult {
            result: result.clone(),
        });
        self.append_tool_message(call, &result.content);
        for pending in remaining {
            self.emit(AgentEvent::ToolCallRequested {
                call: pending.clone(),
            });
            self.persist_tool_call(pending);
            self.update_tool_status(&pending.id, "skipped");
            let skipped = ToolResult::error(
                pending.id.clone(),
                pending.name.clone(),
                "Tool was not executed because the plan was not approved.",
            );
            self.persist_tool_result(&skipped);
            self.emit(AgentEvent::ToolResult {
                result: skipped.clone(),
            });
            self.append_tool_message(pending, &skipped.content);
        }
        self.append_assistant(&final_text, &[]);
        if let Err(msg) = self.transition(AgentState::EvaluatingResult) {
            return self.failed(msg);
        }
        self.finish_completed()
    }

    /// Transition to Recovering, wait, then return to Executing. Only called
    /// when no content has been emitted for the failing attempt.
    async fn backoff_retry(&mut self, err: &ProviderError, retries: u32) -> RetryAction {
        self.warn(format!(
            "Provider error (retryable): {err}. Retrying ({}/{}) after {} ms.",
            retries + 1,
            self.limits.max_retries,
            self.limits.retry_backoff.as_millis()
        ));
        if let Err(msg) = self.transition(AgentState::Recovering) {
            return RetryAction::Failed(msg);
        }
        if !self.limits.retry_backoff.is_zero() {
            tokio::select! {
                _ = self.cancel.cancelled() => return RetryAction::Cancelled,
                _ = tokio::time::sleep(self.limits.retry_backoff) => {}
            }
        }
        if self.cancel.is_cancelled() {
            return RetryAction::Cancelled;
        }
        if let Err(msg) = self.transition(AgentState::Executing) {
            return RetryAction::Failed(msg);
        }
        RetryAction::Retry
    }

    async fn call_model(&mut self, model: &ModelInfo, tool_defs: &[ToolDefinition]) -> CallOutcome {
        let provider = self.provider.clone();
        let mut retries: u32 = 0;
        loop {
            if self.iterations >= self.limits.max_iterations {
                return CallOutcome::Failed {
                    partial_text: String::new(),
                    error: format!(
                        "Reached max iterations ({}) before the model completed.",
                        self.limits.max_iterations
                    ),
                };
            }
            self.iterations += 1;
            let request = ChatRequest {
                model: model.id.clone(),
                system: if self.system_prompt.trim().is_empty() {
                    None
                } else {
                    Some(self.system_prompt.clone())
                },
                messages: self.working.clone(),
                tools: tool_defs.to_vec(),
                temperature: None,
                max_tokens: None,
            };

            let started = tokio::select! {
                _ = self.cancel.cancelled() => return CallOutcome::Cancelled { partial_text: String::new() },
                result = provider.stream_chat(request, self.cancel.clone()) => result,
            };
            let mut stream = match started {
                Ok(stream) => stream,
                Err(err) => {
                    if err.kind == ProviderErrorKind::Cancelled || self.cancel.is_cancelled() {
                        return CallOutcome::Cancelled {
                            partial_text: String::new(),
                        };
                    }
                    if err.retryable && retries < self.limits.max_retries {
                        match self.backoff_retry(&err, retries).await {
                            RetryAction::Retry => {
                                retries += 1;
                                continue;
                            }
                            RetryAction::Cancelled => {
                                return CallOutcome::Cancelled {
                                    partial_text: String::new(),
                                }
                            }
                            RetryAction::Failed(message) => {
                                return CallOutcome::Failed {
                                    partial_text: String::new(),
                                    error: message,
                                }
                            }
                        }
                    }
                    return CallOutcome::Failed {
                        partial_text: String::new(),
                        error: format!(
                            "Provider '{}' request failed: {err}",
                            provider.display_name()
                        ),
                    };
                }
            };

            let mut text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut usage = TokenUsage::default();
            let mut saw_usage = false;
            let mut finish: Option<FinishReason> = None;
            let mut stream_error: Option<ProviderError> = None;
            let mut cancelled_mid_stream = false;

            loop {
                let next = tokio::select! {
                    _ = self.cancel.cancelled() => {
                        cancelled_mid_stream = true;
                        None
                    }
                    next = stream.next() => next,
                };
                if cancelled_mid_stream {
                    break;
                }
                match next {
                    Some(Ok(StreamEvent::TextDelta(delta))) => {
                        text.push_str(&delta);
                        self.emit(AgentEvent::TextDelta { delta });
                    }
                    Some(Ok(StreamEvent::ReasoningSummary(delta))) => {
                        // Provider-supplied short summary only. Raw private
                        // chain-of-thought is never requested or rendered.
                        self.emit(AgentEvent::ReasoningDelta { delta });
                    }
                    Some(Ok(StreamEvent::ToolCall(call))) => calls.push(call),
                    Some(Ok(StreamEvent::Usage(reported))) => {
                        usage = reported;
                        saw_usage = true;
                    }
                    Some(Ok(StreamEvent::Done(reason))) => finish = Some(reason),
                    Some(Err(err)) => {
                        stream_error = Some(err);
                        break;
                    }
                    None => break,
                }
            }

            // Every stream that opened is recorded, even when usage is absent.
            if let Err(err) =
                self.storage
                    .record_model_usage(&self.session_id, provider.id(), &model.id, &usage)
            {
                self.warn(format!("Could not persist model usage: {err}"));
            }
            if saw_usage && !usage.is_empty() {
                self.usage.add(usage);
                self.emit(AgentEvent::Usage {
                    provider: provider.id().to_string(),
                    model: model.id.clone(),
                    usage,
                });
            }

            if cancelled_mid_stream || self.cancel.is_cancelled() {
                return CallOutcome::Cancelled { partial_text: text };
            }
            if let Some(err) = stream_error {
                if err.kind == ProviderErrorKind::Cancelled {
                    return CallOutcome::Cancelled { partial_text: text };
                }
                // Never replay a stream that already emitted content: the
                // transcript would contain duplicates. Retry only empty starts.
                if text.is_empty()
                    && calls.is_empty()
                    && err.retryable
                    && retries < self.limits.max_retries
                {
                    match self.backoff_retry(&err, retries).await {
                        RetryAction::Retry => {
                            retries += 1;
                            continue;
                        }
                        RetryAction::Cancelled => {
                            return CallOutcome::Cancelled { partial_text: text }
                        }
                        RetryAction::Failed(message) => {
                            return CallOutcome::Failed {
                                partial_text: text,
                                error: message,
                            }
                        }
                    }
                }
                return CallOutcome::Failed {
                    partial_text: text,
                    error: format!(
                        "Provider '{}' stream failed: {err}",
                        provider.display_name()
                    ),
                };
            }
            let Some(finish_reason) = finish else {
                return CallOutcome::Failed {
                    partial_text: text,
                    error: format!(
                        "Provider '{}' stream ended before a finish signal.",
                        provider.display_name()
                    ),
                };
            };
            if finish_reason == FinishReason::Cancelled {
                return CallOutcome::Cancelled { partial_text: text };
            }
            return CallOutcome::Ok(ModelResponse {
                text,
                tool_calls: calls,
                finish_reason,
            });
        }
    }

    /// Persist results for the current and all remaining calls after an
    /// interrupt, keeping assistant tool_calls paired with tool messages.
    fn cancel_pending_tools(
        &mut self,
        calls: &[ToolCall],
        from: usize,
        current: Option<&ToolCall>,
    ) -> aurel_protocol::RunOutcome {
        let mut start = from;
        if let Some(current_call) = current {
            let result = ToolResult::error(
                current_call.id.clone(),
                current_call.name.clone(),
                format!(
                    "Tool '{}' was cancelled before it finished.",
                    current_call.name
                ),
            );
            self.deliver_tool_result(current_call, result);
            start = from + 1;
        }
        for call in &calls[start..] {
            self.persist_tool_call(call);
            self.update_tool_status(&call.id, "cancelled");
            let result = ToolResult::error(
                call.id.clone(),
                call.name.clone(),
                format!("Tool '{}' was cancelled before it ran.", call.name),
            );
            self.deliver_tool_result(call, result);
        }
        self.cancelled()
    }

    async fn execute(mut self, conversation: Vec<ChatMessage>) -> aurel_protocol::RunOutcome {
        self.working = conversation;
        self.begin();
        match self.storage.latest_plan(&self.session_id) {
            Ok(Some(stored))
                if matches!(
                    stored.plan.status,
                    PlanStatus::Approved | PlanStatus::InProgress
                ) =>
            {
                self.current_plan = Some((stored.id, stored.plan));
            }
            Ok(_) => {}
            Err(err) => self.warn(format!("Could not load the latest plan: {err}")),
        }

        if let Err(msg) = self.transition(AgentState::Discovering) {
            return self.failed(msg);
        }
        let provider = self.provider.clone();
        let discovery = tokio::select! {
            _ = self.cancel.cancelled() => return self.cancelled(),
            result = provider.discover_models(&self.cancel) => result,
        };
        let models = match discovery {
            Ok(models) => models,
            Err(err) if err.kind == ProviderErrorKind::Cancelled || self.cancel.is_cancelled() => {
                return self.cancelled()
            }
            Err(err) => {
                return self.failed(format!(
                    "Could not discover models from provider '{}': {err}",
                    provider.display_name()
                ))
            }
        };
        let Some(model) = models.into_iter().find(|m| m.matches_id(&self.model_id)) else {
            return self.failed(format!(
                "Model '{}' was not found on provider '{}'. Use `aurel models` or /models to see available models.",
                self.model_id,
                provider.display_name()
            ));
        };

        if let Err(msg) = self.transition(AgentState::Analyzing) {
            return self.failed(msg);
        }
        if !model.capabilities.streaming {
            return self.failed(format!(
                "Model '{}' does not support streaming responses; AUREL requires a streaming provider.",
                model.id
            ));
        }
        let send_tools = model.capabilities.tool_calls && !self.tools.is_empty();
        if !self.tools.is_empty() && !model.capabilities.tool_calls {
            self.warn(format!(
                "Model '{}' reports no tool-calling capability; this turn runs without tools.",
                model.id
            ));
        }
        let tool_defs: Vec<ToolDefinition> = if send_tools {
            self.tools.definitions()
        } else {
            Vec::new()
        };
        if model.capabilities.context_window.is_none() {
            self.warn(format!(
                "Provider did not report a context window for '{}'; a token budget cannot be enforced from provider metadata.",
                model.id
            ));
        }
        if let Err(msg) = self.check_budget(&model, &tool_defs) {
            return self.failed(msg);
        }
        if let Err(msg) = self.transition(AgentState::Planning) {
            return self.failed(msg);
        }

        loop {
            if self.cancel.is_cancelled() {
                return self.cancelled();
            }
            if self.iterations >= self.limits.max_iterations {
                return self.failed(format!(
                    "Reached max iterations ({}) before the model completed.",
                    self.limits.max_iterations
                ));
            }
            self.prune_working_to_budget(&model, &tool_defs);
            if let Err(msg) = self.check_budget(&model, &tool_defs) {
                return self.failed(msg);
            }
            if let Some(limit) = self.limits.max_total_tokens {
                match self.usage.total_or_sum() {
                    Some(used) if used >= limit => {
                        return self.failed(format!(
                            "Token limit reached: provider reported {used} tokens in this turn, at or above the configured limit of {limit}."
                        ))
                    }
                    None if self.iterations > 0 && !self.token_limit_warned => {
                        self.token_limit_warned = true;
                        self.warn(format!(
                            "Provider did not report token usage; the configured turn limit of {limit} tokens cannot be enforced."
                        ));
                    }
                    _ => {}
                }
            }
            if let Err(msg) = self.transition(AgentState::Executing) {
                return self.failed(msg);
            }
            let response = self.call_model(&model, &tool_defs).await;
            let ModelResponse {
                text,
                tool_calls,
                finish_reason,
            } = match response {
                CallOutcome::Ok(response) => response,
                CallOutcome::Cancelled { partial_text } => {
                    self.append_partial_assistant(&partial_text);
                    return self.cancelled();
                }
                CallOutcome::Failed {
                    partial_text,
                    error,
                } => {
                    self.append_partial_assistant(&partial_text);
                    return self.failed(error);
                }
            };

            if finish_reason == FinishReason::ContentFilter {
                self.append_assistant(&text, &[]);
                return self
                    .failed("Provider stopped the response because of its content filter.".into());
            }
            if text.trim().is_empty() && tool_calls.is_empty() {
                return self.failed(format!(
                    "Provider '{}' returned an empty response for model '{}'.",
                    provider.display_name(),
                    model.id
                ));
            }
            if finish_reason == FinishReason::Length && !tool_calls.is_empty() {
                // Tool arguments may be cut off mid-JSON. Never execute the
                // truncated calls, and do not put dangling tool_calls into the
                // transcript; keep only any plain text that was produced.
                self.append_partial_assistant(&text);
                return self.failed(
                    "Provider stopped at its output token limit while emitting tool calls; no tool was executed."
                        .into(),
                );
            }
            self.append_assistant(&text, &tool_calls);

            if tool_calls.is_empty() {
                if self.limits.verification_enabled {
                    if let Err(msg) = self.transition(AgentState::Verifying) {
                        return self.failed(msg);
                    }
                    match &finish_reason {
                        FinishReason::Length => self.warn(
                            "Response reached the provider's output token limit; it may be incomplete."
                                .into(),
                        ),
                        FinishReason::Unknown(reason) => self.warn(format!(
                            "Provider reported an unrecognized finish reason '{reason}'."
                        )),
                        FinishReason::ToolCalls => self.warn(
                            "Provider reported 'tool_calls' without any tool calls.".into(),
                        ),
                        FinishReason::Stop | FinishReason::Cancelled | FinishReason::ContentFilter => {}
                    }
                }
                if let Err(msg) = self.transition(AgentState::Reviewing) {
                    return self.failed(msg);
                }
                if self.cancel.is_cancelled() {
                    return self.cancelled();
                }
                if let Err(msg) = self.transition(AgentState::Completed) {
                    return self.failed(msg);
                }
                return self.outcome(None);
            }

            // Tool loop: assistant tool_calls are in the transcript. Every
            // call must end with a tool message, including denied/cancelled
            // calls, so resumed conversations stay protocol-valid.
            for (index, call) in tool_calls.iter().enumerate() {
                if index > 0 {
                    if let Err(msg) = self.transition(AgentState::Executing) {
                        return self.failed(msg);
                    }
                }
                if self.cancel.is_cancelled() {
                    return self.cancel_pending_tools(&tool_calls, index, None);
                }
                self.emit(AgentEvent::ToolCallRequested { call: call.clone() });
                self.persist_tool_call(call);

                let Some(tool) = self.tools.get(&call.name) else {
                    self.update_tool_status(&call.id, "unknown_tool");
                    let result = ToolResult::error(
                        call.id.clone(),
                        call.name.clone(),
                        format!(
                            "Unknown tool '{}'. Available tools: {}.",
                            call.name,
                            self.tools.names().join(", ")
                        ),
                    );
                    self.deliver_tool_result(call, result.clone());
                    if let Some(outcome) = self.after_tool_result(true, &result.content) {
                        return outcome;
                    }
                    continue;
                };
                let args = match call.parsed_arguments() {
                    Ok(args) => args,
                    Err(err) => {
                        self.update_tool_status(&call.id, "invalid_arguments");
                        let result = ToolResult::error(
                            call.id.clone(),
                            call.name.clone(),
                            format!(
                                "Tool '{}' was not executed because its arguments are not valid JSON: {err}",
                                call.name
                            ),
                        );
                        self.deliver_tool_result(call, result.clone());
                        if let Some(outcome) = self.after_tool_result(true, &result.content) {
                            return outcome;
                        }
                        continue;
                    }
                };

                let request = tool.permission_request(call);
                // Plan control tools validate their own arguments and only touch
                // harness state (plan text and step status); they never touch
                // files, commands, or the network, so they sit outside the
                // permission prompt boundary.
                let check = if tool.is_control() {
                    PermissionCheck::Allowed { source: "control" }
                } else {
                    self.permissions.lock().await.check(&request)
                };
                let allowed = match check {
                    PermissionCheck::Allowed { source } => {
                        self.record_permission_decision(
                            call,
                            &request,
                            PermissionDecision::AllowSession,
                            source,
                        );
                        self.emit(AgentEvent::PermissionDecided {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            decision: PermissionDecision::AllowSession,
                            source: source.to_string(),
                        });
                        true
                    }
                    PermissionCheck::Denied { reason } => {
                        self.record_permission_decision(
                            call,
                            &request,
                            PermissionDecision::Deny,
                            "policy",
                        );
                        self.emit(AgentEvent::PermissionDecided {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            decision: PermissionDecision::Deny,
                            source: "policy".into(),
                        });
                        self.update_tool_status(&call.id, "denied");
                        let result = ToolResult::error(
                            call.id.clone(),
                            call.name.clone(),
                            format!("Permission denied: {reason}"),
                        );
                        self.deliver_tool_result(call, result.clone());
                        if let Some(outcome) = self.after_tool_result(true, &result.content) {
                            return outcome;
                        }
                        false
                    }
                    PermissionCheck::NeedsApproval => {
                        if let Err(msg) = self.transition(AgentState::AwaitingApproval) {
                            return self.failed(msg);
                        }
                        self.emit(AgentEvent::PermissionRequested {
                            request: request.clone(),
                        });
                        let decision = tokio::select! {
                            _ = self.cancel.cancelled() => {
                                self.record_permission_decision(call, &request, PermissionDecision::Deny, "cancelled");
                                return self.cancel_pending_tools(&tool_calls, index, None);
                            }
                            decision = self.approval.decide(request.clone()) => decision,
                        };
                        if self.cancel.is_cancelled() {
                            self.record_permission_decision(
                                call,
                                &request,
                                PermissionDecision::Deny,
                                "cancelled",
                            );
                            return self.cancel_pending_tools(&tool_calls, index, None);
                        }
                        // `Ask` is not a final answer; unresolved means denied.
                        let decision = if decision == PermissionDecision::Ask {
                            PermissionDecision::Deny
                        } else {
                            decision
                        };
                        let project_changed = {
                            let mut engine = self.permissions.lock().await;
                            engine.apply(&request, decision)
                        };
                        if project_changed {
                            for permission in &request.permissions {
                                if let Err(err) = self
                                    .storage
                                    .add_project_grant(&self.project_root, *permission)
                                {
                                    self.warn(format!(
                                        "Could not persist project permission grant: {err}"
                                    ));
                                }
                            }
                        }
                        if decision == PermissionDecision::AllowSession {
                            for permission in &request.permissions {
                                if let Err(err) = self
                                    .storage
                                    .add_session_grant(&self.session_id, *permission)
                                {
                                    self.warn(format!(
                                        "Could not persist session permission grant: {err}"
                                    ));
                                }
                            }
                        }
                        self.record_permission_decision(call, &request, decision, "user");
                        self.emit(AgentEvent::PermissionDecided {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            decision,
                            source: "user".into(),
                        });
                        if decision == PermissionDecision::Deny {
                            self.update_tool_status(&call.id, "denied");
                            let result = ToolResult::error(
                                call.id.clone(),
                                call.name.clone(),
                                format!(
                                    "Permission denied for '{}'. The tool was not executed.",
                                    call.name
                                ),
                            );
                            self.deliver_tool_result(call, result.clone());
                            if let Some(outcome) = self.after_tool_result(true, &result.content) {
                                return outcome;
                            }
                            false
                        } else {
                            if let Err(msg) = self.transition(AgentState::Executing) {
                                return self.failed(msg);
                            }
                            true
                        }
                    }
                };
                if !allowed {
                    continue;
                }

                let external_allowed = request.permissions.contains(&PermissionClass::ExternalDir);
                self.update_tool_status(&call.id, "running");
                self.emit(AgentEvent::ToolStarted {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    summary: request.summary.clone(),
                });

                if tool.is_control() {
                    let outcome = self.handle_control_tool(call, &args).await;
                    match outcome {
                        ControlOutcome::Continue(result) => {
                            self.update_tool_status(
                                &call.id,
                                if result.is_error {
                                    "failed"
                                } else {
                                    "completed"
                                },
                            );
                            self.deliver_tool_result(call, result.clone());
                            if let Some(failed) =
                                self.after_tool_result(result.is_error, &result.content)
                            {
                                return failed;
                            }
                            continue;
                        }
                        ControlOutcome::Stop { result, final_text } => {
                            self.update_tool_status(&call.id, "completed");
                            return self.finish_plan_stop(
                                call,
                                result,
                                &tool_calls[index + 1..],
                                final_text,
                            );
                        }
                        ControlOutcome::Cancelled => {
                            self.update_tool_status(&call.id, "cancelled");
                            return self.cancel_pending_tools(&tool_calls, index, Some(call));
                        }
                    }
                }

                if let Err(msg) = self.transition(AgentState::WaitingForTool) {
                    return self.failed(msg);
                }

                let tool_cancel = self.cancel.child_token();
                let ctx = ToolContext::new(
                    self.project_root.clone(),
                    self.limits.max_output_bytes,
                    tool_cancel.clone(),
                )
                .with_external_dirs(external_allowed);
                let affected = tool.affected_paths(&args);
                let mut snapshots = if affected.is_empty() {
                    None
                } else {
                    Some(journal::snapshot_before(
                        &self.project_root,
                        &affected,
                        external_allowed,
                    ))
                };
                enum Execution {
                    Done(Result<ToolOutput, ToolError>),
                    Timeout,
                    Cancelled,
                }
                let tool_future = tool.execute(args, &ctx);
                let execution = tokio::select! {
                    _ = self.cancel.cancelled() => {
                        tool_cancel.cancel();
                        Execution::Cancelled
                    }
                    result = tokio::time::timeout(self.limits.tool_timeout, tool_future) => match result {
                        Ok(result) => Execution::Done(result),
                        Err(_) => {
                            tool_cancel.cancel();
                            Execution::Timeout
                        }
                    }
                };
                if let Some(entries) = snapshots.take() {
                    journal::record_after(&self.storage, &self.session_id, &call.id, entries);
                }
                let result = match execution {
                    Execution::Cancelled => {
                        self.update_tool_status(&call.id, "cancelled");
                        return self.cancel_pending_tools(&tool_calls, index, Some(call));
                    }
                    Execution::Timeout => {
                        self.update_tool_status(&call.id, "timed_out");
                        ToolResult::error(
                            call.id.clone(),
                            call.name.clone(),
                            format!(
                                "Tool '{}' timed out after {:.1} seconds.",
                                call.name,
                                self.limits.tool_timeout.as_secs_f64()
                            ),
                        )
                    }
                    Execution::Done(Ok(output)) => {
                        self.update_tool_status(&call.id, "completed");
                        ToolResult {
                            tool_call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            content: output.content,
                            is_error: false,
                            truncated: output.truncated,
                        }
                    }
                    Execution::Done(Err(err)) => {
                        if err == ToolError::Cancelled && self.cancel.is_cancelled() {
                            self.update_tool_status(&call.id, "cancelled");
                            return self.cancel_pending_tools(&tool_calls, index, Some(call));
                        }
                        self.update_tool_status(&call.id, "failed");
                        ToolResult::error(
                            call.id.clone(),
                            call.name.clone(),
                            format!("Tool '{}' failed: {err}", call.name),
                        )
                    }
                };
                self.deliver_tool_result(call, result.clone());
                if let Some(outcome) = self.after_tool_result(result.is_error, &result.content) {
                    return outcome;
                }
            }

            if let Err(msg) = self.transition(AgentState::Planning) {
                return self.failed(msg);
            }
        }
    }
}

fn parse_submit_plan(args: &Value) -> Result<Plan, String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "arguments must be a JSON object".to_string())?;
    if let Some(extra) = obj
        .keys()
        .find(|key| !matches!(key.as_str(), "title" | "summary" | "steps"))
    {
        return Err(format!("unexpected argument '{extra}'"));
    }
    let title = match obj.get("title") {
        Some(Value::String(value)) if !value.trim().is_empty() => value.trim().to_string(),
        Some(Value::String(_)) => return Err("title must not be empty".into()),
        Some(_) => return Err("title must be a string".into()),
        None => return Err("missing required argument 'title'".into()),
    };
    let summary = match obj.get("summary") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err("summary must be a string".into()),
    };
    let raw_steps = match obj.get("steps") {
        Some(Value::Array(steps)) => steps,
        Some(_) => return Err("steps must be an array".into()),
        None => return Err("missing required argument 'steps'".into()),
    };
    if raw_steps.len() > Plan::MAX_STEPS {
        return Err(format!(
            "plan must contain at most {} steps",
            Plan::MAX_STEPS
        ));
    }
    let mut steps = Vec::with_capacity(raw_steps.len());
    for (index, raw) in raw_steps.iter().enumerate() {
        let number = index + 1;
        let step = raw
            .as_object()
            .ok_or_else(|| format!("step {number} must be an object"))?;
        if let Some(extra) = step.keys().find(|key| {
            !matches!(
                key.as_str(),
                "title" | "description" | "target_files" | "rationale" | "done_check"
            )
        }) {
            return Err(format!("step {number} has unexpected argument '{extra}'"));
        }
        let field = |name: &str| -> Result<String, String> {
            match step.get(name) {
                Some(Value::String(value)) if !value.trim().is_empty() => {
                    Ok(value.trim().to_string())
                }
                Some(Value::String(_)) => Err(format!("step {number} {name} must not be empty")),
                Some(_) => Err(format!("step {number} {name} must be a string")),
                None => Err(format!(
                    "step {number} is missing required argument '{name}'"
                )),
            }
        };
        let description = match step.get("description") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(value)) => value.clone(),
            Some(_) => return Err(format!("step {number} description must be a string")),
        };
        let target_files = match step.get("target_files") {
            Some(Value::Array(files)) => {
                let mut out = Vec::with_capacity(files.len());
                for file in files {
                    match file {
                        Value::String(value) if !value.trim().is_empty() => {
                            out.push(value.trim().to_string())
                        }
                        Value::String(_) => {
                            return Err(format!("step {number} contains an empty target file"))
                        }
                        _ => {
                            return Err(format!("step {number} target_files must contain strings"))
                        }
                    }
                }
                out
            }
            Some(_) => return Err(format!("step {number} target_files must be an array")),
            None => {
                return Err(format!(
                    "step {number} is missing required argument 'target_files'"
                ))
            }
        };
        steps.push(PlanStep {
            title: field("title")?,
            description,
            target_files,
            rationale: field("rationale")?,
            done_check: field("done_check")?,
            status: PlanStepStatus::Pending,
        });
    }
    let plan = Plan {
        title,
        summary,
        steps,
        status: PlanStatus::Proposed,
    };
    plan.validate()?;
    Ok(plan)
}

fn parse_update_plan_step(args: &Value) -> Result<(usize, PlanStepStatus, String), String> {
    let obj = args
        .as_object()
        .ok_or_else(|| "arguments must be a JSON object".to_string())?;
    if let Some(extra) = obj
        .keys()
        .find(|key| !matches!(key.as_str(), "step" | "status" | "note"))
    {
        return Err(format!("unexpected argument '{extra}'"));
    }
    let step = match obj.get("step") {
        Some(Value::Number(number)) => number
            .as_u64()
            .filter(|value| *value >= 1 && *value <= 1_000)
            .ok_or_else(|| "'step' must be a positive integer".to_string())?
            as usize,
        Some(_) => return Err("'step' must be a positive integer".into()),
        None => return Err("missing required argument 'step'".into()),
    };
    let status_text = match obj.get("status") {
        Some(Value::String(value)) => value.clone(),
        Some(_) => return Err("'status' must be a string".into()),
        None => return Err("missing required argument 'status'".into()),
    };
    let status = status_text.parse::<PlanStepStatus>()?;
    if status == PlanStepStatus::Pending {
        return Err("'pending' is not a valid update status".into());
    }
    let note = match obj.get("note") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) if value.chars().count() <= 2_000 => value.clone(),
        Some(Value::String(_)) => return Err("'note' must be at most 2000 characters".into()),
        Some(_) => return Err("'note' must be a string".into()),
    };
    Ok((step, status, note))
}

/// Coarse request-size estimate: one token per four bytes plus message
/// framing. Used only for budget enforcement; reported usage is never derived
/// from it.
fn estimate_request_tokens(
    system: &str,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
) -> u64 {
    let mut bytes = system.len() as u64;
    for message in messages {
        bytes += message.content.len() as u64;
        bytes += message
            .tool_calls
            .iter()
            .map(|c| c.name.len() + c.arguments.len())
            .sum::<usize>() as u64;
    }
    for tool in tools {
        bytes += tool.name.len() as u64
            + tool.description.len() as u64
            + tool.parameters.to_string().len() as u64;
    }
    let framing = 8u64.saturating_mul(messages.len() as u64 + 1);
    bytes.div_ceil(4) + framing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_estimate_grows_with_messages_and_tools() {
        let base = estimate_request_tokens("system", &[ChatMessage::user("hi")], &[]);
        let more = estimate_request_tokens(
            "system",
            &[
                ChatMessage::user("hi"),
                ChatMessage::assistant("more text here"),
            ],
            &[],
        );
        assert!(more > base);
        let tool = ToolDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: serde_json::json!({"type": "object"}),
        };
        let with_tool = estimate_request_tokens("system", &[ChatMessage::user("hi")], &[tool]);
        assert!(with_tool > base);
    }
}
