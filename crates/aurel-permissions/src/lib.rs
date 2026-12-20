//! Default-deny permission decisions at the tool boundary.
//!
//! Nothing runs unless the engine allows it. The engine does not prompt users
//! itself; when it returns `NeedsApproval`, the agent asks the approval handler
//! and feeds the answer back through `apply`.

use aurel_protocol::{
    DefaultPolicy, ExecutionMode, PermissionClass, PermissionDecision, PermissionRequest,
};
use std::collections::BTreeSet;

/// Result of evaluating a request against current policy and grants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionCheck {
    /// May run. `source` records why (auto, plan, grant, ...).
    Allowed { source: &'static str },
    /// Stop and ask the approval handler.
    NeedsApproval,
    /// Must not run. The reason is safe to show to the user and the model.
    Denied { reason: String },
}

/// Pure policy engine. One instance belongs to one session.
#[derive(Clone, Debug)]
pub struct PermissionEngine {
    mode: ExecutionMode,
    default_policy: DefaultPolicy,
    allow_network: bool,
    project_grants: BTreeSet<PermissionClass>,
    session_grants: BTreeSet<PermissionClass>,
}

impl PermissionEngine {
    pub fn new(
        mode: ExecutionMode,
        default_policy: DefaultPolicy,
        allow_network: bool,
        project_grants: impl IntoIterator<Item = PermissionClass>,
        session_grants: impl IntoIterator<Item = PermissionClass>,
    ) -> Self {
        Self {
            mode,
            default_policy,
            allow_network,
            project_grants: project_grants.into_iter().collect(),
            session_grants: session_grants.into_iter().collect(),
        }
    }

    pub fn mode(&self) -> ExecutionMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: ExecutionMode) {
        self.mode = mode;
    }

    /// Change the in-memory fallback policy for this session only. It never
    /// edits the user's config file.
    pub fn set_default_policy(&mut self, policy: DefaultPolicy) {
        self.default_policy = policy;
    }

    /// Add one session grant in memory. The caller persists it.
    pub fn grant_session(&mut self, permission: PermissionClass) {
        self.session_grants.insert(permission);
    }

    /// Add one project grant in memory (and its session grant). Returns true
    /// when the project set changed.
    pub fn grant_project(&mut self, permission: PermissionClass) -> bool {
        self.session_grants.insert(permission);
        self.project_grants.insert(permission)
    }

    /// Remove one session grant. Returns true when a grant was removed.
    pub fn revoke_session(&mut self, permission: PermissionClass) -> bool {
        self.session_grants.remove(&permission)
    }

    /// Remove one project grant in memory. The caller persists the removal.
    pub fn revoke_project(&mut self, permission: PermissionClass) -> bool {
        self.session_grants.remove(&permission);
        self.project_grants.remove(&permission)
    }

    /// Clear all in-memory session grants. Returns true when anything changed.
    pub fn clear_session_grants(&mut self) -> bool {
        let changed = !self.session_grants.is_empty();
        self.session_grants.clear();
        changed
    }

    pub fn default_policy(&self) -> DefaultPolicy {
        self.default_policy
    }

    pub fn allow_network(&self) -> bool {
        self.allow_network
    }

    pub fn project_grants(&self) -> &BTreeSet<PermissionClass> {
        &self.project_grants
    }

    pub fn session_grants(&self) -> &BTreeSet<PermissionClass> {
        &self.session_grants
    }

    /// Evaluate a tool's required permissions. Every class must pass. Plan mode
    /// is strictly read-only, network stays hard-denied unless configured, and
    /// with no applicable grant the configured default policy applies.
    pub fn check(&self, request: &PermissionRequest) -> PermissionCheck {
        if request.permissions.is_empty() {
            return PermissionCheck::Denied {
                reason: "tool declares no permission class; denied by default".into(),
            };
        }

        // A disabled network is a hard security boundary in every mode.
        if !self.allow_network && request.permissions.contains(&PermissionClass::Network) {
            return PermissionCheck::Denied {
                reason:
                    "network access is disabled by configuration (security.allow_network = false)"
                        .into(),
            };
        }

        // Plan mode never mutates, even with existing grants or auto mode.
        if self.mode == ExecutionMode::Plan {
            if let Some(blocked) = request.permissions.iter().find(|p| !p.is_read_only()) {
                return PermissionCheck::Denied {
                    reason: format!("plan mode is read-only; '{blocked}' is blocked"),
                };
            }
            return PermissionCheck::Allowed { source: "plan" };
        }

        if self.mode == ExecutionMode::Auto
            && request
                .permissions
                .iter()
                .all(|p| auto_allowed(*p, self.allow_network))
        {
            return PermissionCheck::Allowed { source: "auto" };
        }

        if request
            .permissions
            .iter()
            .all(|p| self.session_grants.contains(p))
        {
            return PermissionCheck::Allowed {
                source: "session_grant",
            };
        }
        if request
            .permissions
            .iter()
            .all(|p| self.project_grants.contains(p))
        {
            return PermissionCheck::Allowed {
                source: "project_grant",
            };
        }
        if request
            .permissions
            .iter()
            .all(|p| self.session_grants.contains(p) || self.project_grants.contains(p))
        {
            return PermissionCheck::Allowed { source: "grant" };
        }

        match self.default_policy {
            DefaultPolicy::Ask => PermissionCheck::NeedsApproval,
            DefaultPolicy::Deny => PermissionCheck::Denied {
                reason: format!(
                    "denied by default policy ({}) for {}",
                    request
                        .permissions
                        .iter()
                        .map(|p| p.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                    request.tool_name
                ),
            },
        }
    }

    /// Apply an approval answer to the grant sets. Returns `true` when the
    /// project grant set changed (the caller must persist it).
    pub fn apply(&mut self, request: &PermissionRequest, decision: PermissionDecision) -> bool {
        let mut project_changed = false;
        match decision {
            PermissionDecision::AllowSession => {
                self.session_grants
                    .extend(request.permissions.iter().copied());
            }
            PermissionDecision::AllowProject => {
                for permission in &request.permissions {
                    self.session_grants.insert(*permission);
                    project_changed |= self.project_grants.insert(*permission);
                }
            }
            PermissionDecision::Deny | PermissionDecision::Ask => {}
        }
        project_changed
    }
}

/// Classes that `--auto` may run without prompting. External directories and
/// MCP tools still need explicit grants. Network needs `allow_network = true`.
fn auto_allowed(class: PermissionClass, allow_network: bool) -> bool {
    match class {
        PermissionClass::ReadProject
        | PermissionClass::WriteProject
        | PermissionClass::Delete
        | PermissionClass::RunCommand
        | PermissionClass::InstallDeps
        | PermissionClass::ModifyGit => true,
        PermissionClass::Network => allow_network,
        PermissionClass::ExternalDir | PermissionClass::McpTool => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(classes: &[PermissionClass]) -> PermissionRequest {
        PermissionRequest {
            tool_call_id: "c1".into(),
            tool_name: "test_tool".into(),
            permissions: classes.to_vec(),
            summary: "test".into(),
            detail: None,
            risk: "test risk".into(),
        }
    }

    #[test]
    fn ask_policy_requires_approval_by_default() {
        let engine =
            PermissionEngine::new(ExecutionMode::Approval, DefaultPolicy::Ask, false, [], []);
        assert_eq!(
            engine.check(&request(&[PermissionClass::ReadProject])),
            PermissionCheck::NeedsApproval
        );
    }

    #[test]
    fn deny_policy_denies_without_asking() {
        let engine =
            PermissionEngine::new(ExecutionMode::Approval, DefaultPolicy::Deny, false, [], []);
        assert!(matches!(
            engine.check(&request(&[PermissionClass::ReadProject])),
            PermissionCheck::Denied { .. }
        ));
    }

    #[test]
    fn empty_permissions_are_denied() {
        let engine = PermissionEngine::new(ExecutionMode::Auto, DefaultPolicy::Ask, true, [], []);
        assert!(matches!(
            engine.check(&request(&[])),
            PermissionCheck::Denied { .. }
        ));
    }

    #[test]
    fn session_and_project_grants_allow() {
        let mut engine = PermissionEngine::new(
            ExecutionMode::Approval,
            DefaultPolicy::Deny,
            false,
            [PermissionClass::ReadProject],
            [],
        );
        assert_eq!(
            engine.check(&request(&[PermissionClass::ReadProject])),
            PermissionCheck::Allowed {
                source: "project_grant"
            }
        );
        assert!(!engine.apply(
            &request(&[PermissionClass::WriteProject]),
            PermissionDecision::AllowSession
        ));
        assert_eq!(
            engine.check(&request(&[PermissionClass::WriteProject])),
            PermissionCheck::Allowed {
                source: "session_grant"
            }
        );
    }

    #[test]
    fn allow_project_updates_project_set_and_reports_change() {
        let mut engine =
            PermissionEngine::new(ExecutionMode::Approval, DefaultPolicy::Ask, false, [], []);
        let req = request(&[PermissionClass::ReadProject]);
        assert!(engine.apply(&req, PermissionDecision::AllowProject));
        assert!(!engine.apply(&req, PermissionDecision::AllowProject));
        assert!(engine
            .project_grants()
            .contains(&PermissionClass::ReadProject));
        assert!(engine
            .session_grants()
            .contains(&PermissionClass::ReadProject));
    }

    #[test]
    fn deny_and_ask_do_not_grant() {
        let mut engine =
            PermissionEngine::new(ExecutionMode::Approval, DefaultPolicy::Ask, false, [], []);
        let req = request(&[PermissionClass::ReadProject]);
        assert!(!engine.apply(&req, PermissionDecision::Deny));
        assert!(!engine.apply(&req, PermissionDecision::Ask));
        assert!(engine.session_grants().is_empty());
        assert!(engine.project_grants().is_empty());
    }

    #[test]
    fn plan_mode_allows_only_read_only_tools() {
        let engine = PermissionEngine::new(
            ExecutionMode::Plan,
            DefaultPolicy::Deny,
            true,
            PermissionClass::ALL,
            PermissionClass::ALL,
        );
        assert_eq!(
            engine.check(&request(&[PermissionClass::ReadProject])),
            PermissionCheck::Allowed { source: "plan" }
        );
        for class in PermissionClass::ALL {
            if !class.is_read_only() {
                assert!(
                    matches!(
                        engine.check(&request(&[class])),
                        PermissionCheck::Denied { .. }
                    ),
                    "plan mode must deny {class}"
                );
            }
        }
        assert!(matches!(
            engine.check(&request(&[
                PermissionClass::ReadProject,
                PermissionClass::WriteProject
            ])),
            PermissionCheck::Denied { .. }
        ));
    }

    #[test]
    fn auto_mode_allows_project_work_but_not_ungranted_external_or_mcp() {
        let engine = PermissionEngine::new(ExecutionMode::Auto, DefaultPolicy::Ask, false, [], []);
        for class in [
            PermissionClass::ReadProject,
            PermissionClass::WriteProject,
            PermissionClass::Delete,
            PermissionClass::RunCommand,
            PermissionClass::InstallDeps,
            PermissionClass::ModifyGit,
        ] {
            assert_eq!(
                engine.check(&request(&[class])),
                PermissionCheck::Allowed { source: "auto" },
                "auto should allow {class}"
            );
        }
        assert!(matches!(
            engine.check(&request(&[PermissionClass::ExternalDir])),
            PermissionCheck::NeedsApproval
        ));
        assert!(matches!(
            engine.check(&request(&[PermissionClass::McpTool])),
            PermissionCheck::NeedsApproval
        ));
    }

    #[test]
    fn network_is_hard_denied_unless_configured() {
        for mode in [
            ExecutionMode::Approval,
            ExecutionMode::Plan,
            ExecutionMode::Auto,
        ] {
            let engine = PermissionEngine::new(
                mode,
                DefaultPolicy::Ask,
                false,
                PermissionClass::ALL,
                PermissionClass::ALL,
            );
            assert!(matches!(
                engine.check(&request(&[PermissionClass::Network])),
                PermissionCheck::Denied { .. }
            ));
        }
        let engine = PermissionEngine::new(ExecutionMode::Auto, DefaultPolicy::Ask, true, [], []);
        assert_eq!(
            engine.check(&request(&[PermissionClass::Network])),
            PermissionCheck::Allowed { source: "auto" }
        );
    }

    #[test]
    fn multi_permission_request_requires_all_grants() {
        let engine = PermissionEngine::new(
            ExecutionMode::Approval,
            DefaultPolicy::Ask,
            true,
            [PermissionClass::ReadProject],
            [],
        );
        assert_eq!(
            engine.check(&request(&[
                PermissionClass::ReadProject,
                PermissionClass::WriteProject
            ])),
            PermissionCheck::NeedsApproval
        );
    }

    #[test]
    fn revoking_grants_and_changing_default_policy_edits_effective_policy() {
        let mut engine = PermissionEngine::new(
            ExecutionMode::Approval,
            DefaultPolicy::Ask,
            false,
            [PermissionClass::ReadProject, PermissionClass::WriteProject],
            [PermissionClass::ReadProject, PermissionClass::WriteProject],
        );
        let write = request(&[PermissionClass::WriteProject]);
        assert!(engine.revoke_project(PermissionClass::WriteProject));
        assert!(!engine.revoke_project(PermissionClass::WriteProject));
        assert!(!engine
            .session_grants()
            .contains(&PermissionClass::WriteProject));
        assert_eq!(engine.check(&write), PermissionCheck::NeedsApproval);
        engine.set_default_policy(DefaultPolicy::Deny);
        assert!(matches!(
            engine.check(&write),
            PermissionCheck::Denied { .. }
        ));
        assert!(engine.revoke_session(PermissionClass::ReadProject));
        assert!(!engine.revoke_session(PermissionClass::ReadProject));
        assert!(!engine.clear_session_grants());
    }

    #[test]
    fn changing_mode_changes_decisions() {
        let mut engine =
            PermissionEngine::new(ExecutionMode::Approval, DefaultPolicy::Ask, false, [], []);
        let req = request(&[PermissionClass::ReadProject]);
        assert_eq!(engine.check(&req), PermissionCheck::NeedsApproval);
        engine.set_mode(ExecutionMode::Plan);
        assert_eq!(
            engine.check(&req),
            PermissionCheck::Allowed { source: "plan" }
        );
        engine.set_mode(ExecutionMode::Auto);
        assert_eq!(
            engine.check(&req),
            PermissionCheck::Allowed { source: "auto" }
        );
    }
}
