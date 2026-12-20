//! Approval handlers bridge the agent's permission boundary to an interface.

use async_trait::async_trait;
use aurel_protocol::{PermissionDecision, PermissionRequest, Plan, PlanDecision};
use tokio::sync::{mpsc, oneshot};

/// Answers `NeedsApproval` permission checks. Returning `Ask` is treated as
/// `Deny` by the agent because it is not a final answer.
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn decide(&self, request: PermissionRequest) -> PermissionDecision;
}

/// Approves every requested permission for the session. Used by `--auto` and
/// by tests that focus on non-permission behavior.
#[derive(Debug, Default, Clone, Copy)]
pub struct AutoApprove;

#[async_trait]
impl ApprovalHandler for AutoApprove {
    async fn decide(&self, _request: PermissionRequest) -> PermissionDecision {
        PermissionDecision::AllowSession
    }
}

/// Denies every request. Used by noninteractive runs where no user can answer.
#[derive(Debug, Default, Clone, Copy)]
pub struct NonInteractiveApproval;

#[async_trait]
impl ApprovalHandler for NonInteractiveApproval {
    async fn decide(&self, _request: PermissionRequest) -> PermissionDecision {
        PermissionDecision::Deny
    }
}

/// Always returns a fixed answer. Useful for tests of deny and project grants.
#[derive(Debug, Clone, Copy)]
pub struct FixedApproval(pub PermissionDecision);

#[async_trait]
impl ApprovalHandler for FixedApproval {
    async fn decide(&self, _request: PermissionRequest) -> PermissionDecision {
        self.0
    }
}

/// A permission prompt delivered to an interactive front end (the TUI).
#[derive(Debug)]
pub struct ApprovalPrompt {
    pub request: PermissionRequest,
    pub responder: oneshot::Sender<PermissionDecision>,
}

/// Sends prompts to a UI channel and waits for its answer. If the UI goes away
/// or drops the responder, the request is denied.
#[derive(Clone)]
pub struct ChannelApprovalHandler {
    tx: mpsc::UnboundedSender<ApprovalPrompt>,
}

impl ChannelApprovalHandler {
    pub fn new(tx: mpsc::UnboundedSender<ApprovalPrompt>) -> Self {
        Self { tx }
    }

    /// Create a linked handler and prompt receiver.
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<ApprovalPrompt>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self::new(tx), rx)
    }
}

#[async_trait]
impl ApprovalHandler for ChannelApprovalHandler {
    async fn decide(&self, request: PermissionRequest) -> PermissionDecision {
        let (responder, receiver) = oneshot::channel();
        if self.tx.send(ApprovalPrompt { request, responder }).is_err() {
            return PermissionDecision::Deny;
        }
        receiver.await.unwrap_or(PermissionDecision::Deny)
    }
}

/// Answers the plan gate. The agent asks before executing a plan submitted in
/// plan mode. Returning `Reject` (or dropping the responder) is fail-closed.
#[async_trait]
pub trait PlanApprovalHandler: Send + Sync {
    async fn decide(&self, plan: Plan) -> PlanDecision;
}

/// Approves every plan without asking. Used by auto mode and tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct AutoApprovePlans;

#[async_trait]
impl PlanApprovalHandler for AutoApprovePlans {
    async fn decide(&self, _plan: Plan) -> PlanDecision {
        PlanDecision::Approve
    }
}

/// Rejects every plan. Noninteractive runs cannot approve a plan, so the plan
/// is saved and no write or command runs.
#[derive(Debug, Default, Clone, Copy)]
pub struct NonInteractivePlanApproval;

#[async_trait]
impl PlanApprovalHandler for NonInteractivePlanApproval {
    async fn decide(&self, _plan: Plan) -> PlanDecision {
        PlanDecision::Reject
    }
}

/// Always returns a fixed plan decision. Useful for tests.
#[derive(Debug, Clone, Copy)]
pub struct FixedPlanApproval(pub PlanDecision);

#[async_trait]
impl PlanApprovalHandler for FixedPlanApproval {
    async fn decide(&self, _plan: Plan) -> PlanDecision {
        self.0
    }
}

/// A plan approval prompt delivered to an interactive front end.
#[derive(Debug)]
pub struct PlanApprovalPrompt {
    pub plan: Plan,
    pub responder: oneshot::Sender<PlanDecision>,
}

/// Sends plan prompts to a UI channel and waits for its answer. A dropped
/// responder or closed channel rejects the plan.
#[derive(Clone)]
pub struct ChannelPlanApprovalHandler {
    tx: mpsc::UnboundedSender<PlanApprovalPrompt>,
}

impl ChannelPlanApprovalHandler {
    pub fn new(tx: mpsc::UnboundedSender<PlanApprovalPrompt>) -> Self {
        Self { tx }
    }

    pub fn channel() -> (Self, mpsc::UnboundedReceiver<PlanApprovalPrompt>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self::new(tx), rx)
    }
}

#[async_trait]
impl PlanApprovalHandler for ChannelPlanApprovalHandler {
    async fn decide(&self, plan: Plan) -> PlanDecision {
        let (responder, receiver) = oneshot::channel();
        if self
            .tx
            .send(PlanApprovalPrompt { plan, responder })
            .is_err()
        {
            return PlanDecision::Reject;
        }
        receiver.await.unwrap_or(PlanDecision::Reject)
    }
}
