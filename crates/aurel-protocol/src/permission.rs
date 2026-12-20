use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// How a turn may use tools.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Ask the user at the permission boundary. The default.
    #[default]
    Approval,
    /// Read-only investigation and planning. Mutating tools are denied.
    Plan,
    /// The user explicitly opted into unattended execution for this run.
    Auto,
}

impl ExecutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionMode::Approval => "approval",
            ExecutionMode::Plan => "plan",
            ExecutionMode::Auto => "auto",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ExecutionMode::Approval => "Approval",
            ExecutionMode::Plan => "Plan",
            ExecutionMode::Auto => "Auto",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ExecutionMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "approval" => Ok(ExecutionMode::Approval),
            "plan" => Ok(ExecutionMode::Plan),
            "auto" => Ok(ExecutionMode::Auto),
            other => Err(format!(
                "invalid execution mode '{other}' (expected approval, plan or auto)"
            )),
        }
    }
}

/// What happens when no session or project grant exists.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DefaultPolicy {
    /// Stop and ask the approval handler. Unanswered requests are denied.
    #[default]
    Ask,
    /// Deny without asking.
    Deny,
}

impl DefaultPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            DefaultPolicy::Ask => "ask",
            DefaultPolicy::Deny => "deny",
        }
    }
}

impl fmt::Display for DefaultPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DefaultPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ask" => Ok(DefaultPolicy::Ask),
            "deny" => Ok(DefaultPolicy::Deny),
            other => Err(format!(
                "invalid default policy '{other}' (expected ask or deny)"
            )),
        }
    }
}

/// Capability boundary guarded by the permission engine.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum PermissionClass {
    ReadProject,
    WriteProject,
    Delete,
    RunCommand,
    InstallDeps,
    ModifyGit,
    Network,
    ExternalDir,
    McpTool,
}

impl PermissionClass {
    pub const ALL: [PermissionClass; 9] = [
        PermissionClass::ReadProject,
        PermissionClass::WriteProject,
        PermissionClass::Delete,
        PermissionClass::RunCommand,
        PermissionClass::InstallDeps,
        PermissionClass::ModifyGit,
        PermissionClass::Network,
        PermissionClass::ExternalDir,
        PermissionClass::McpTool,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            PermissionClass::ReadProject => "read_project",
            PermissionClass::WriteProject => "write_project",
            PermissionClass::Delete => "delete",
            PermissionClass::RunCommand => "run_commands",
            PermissionClass::InstallDeps => "install_dependencies",
            PermissionClass::ModifyGit => "modify_git",
            PermissionClass::Network => "network",
            PermissionClass::ExternalDir => "external_directories",
            PermissionClass::McpTool => "mcp_tools",
        }
    }

    /// True when the class cannot change the project or reach outside it.
    pub fn is_read_only(self) -> bool {
        matches!(self, PermissionClass::ReadProject)
    }
}

impl fmt::Display for PermissionClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PermissionClass {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        PermissionClass::ALL
            .into_iter()
            .find(|class| {
                class.as_str() == value.trim()
                    || format!("{:?}", class).eq_ignore_ascii_case(value.trim())
            })
            .ok_or_else(|| format!("unknown permission class '{value}'"))
    }
}

/// Answer at the permission boundary. `Ask` is the unresolved state; it is
/// never returned by an approval handler as a final answer.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    #[default]
    Ask,
    AllowSession,
    AllowProject,
    Deny,
}

impl PermissionDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionDecision::Ask => "ask",
            PermissionDecision::AllowSession => "allow_session",
            PermissionDecision::AllowProject => "allow_project",
            PermissionDecision::Deny => "deny",
        }
    }
}

impl fmt::Display for PermissionDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A concrete permission question raised by a tool before it runs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionRequest {
    pub tool_call_id: String,
    pub tool_name: String,
    pub permissions: Vec<PermissionClass>,
    /// Short, safe description of what the tool will touch.
    pub summary: String,
    /// Optional detail. Tool arguments and file contents are untrusted data.
    #[serde(default)]
    pub detail: Option<String>,
    /// Short risk line shown in the approval panel.
    #[serde(default)]
    pub risk: String,
}
