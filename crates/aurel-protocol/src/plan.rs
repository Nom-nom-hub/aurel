use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// Lifecycle of a persisted plan.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    #[default]
    Draft,
    Proposed,
    Approved,
    Rejected,
    InProgress,
    Completed,
    Failed,
}

impl PlanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PlanStatus::Draft => "draft",
            PlanStatus::Proposed => "proposed",
            PlanStatus::Approved => "approved",
            PlanStatus::Rejected => "rejected",
            PlanStatus::InProgress => "in_progress",
            PlanStatus::Completed => "completed",
            PlanStatus::Failed => "failed",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PlanStatus::Draft => "draft",
            PlanStatus::Proposed => "awaiting approval",
            PlanStatus::Approved => "approved",
            PlanStatus::Rejected => "rejected",
            PlanStatus::InProgress => "in progress",
            PlanStatus::Completed => "completed",
            PlanStatus::Failed => "failed",
        }
    }
}

impl fmt::Display for PlanStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PlanStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "draft" => Ok(PlanStatus::Draft),
            "proposed" => Ok(PlanStatus::Proposed),
            "approved" => Ok(PlanStatus::Approved),
            "rejected" => Ok(PlanStatus::Rejected),
            "in_progress" => Ok(PlanStatus::InProgress),
            "completed" => Ok(PlanStatus::Completed),
            "failed" => Ok(PlanStatus::Failed),
            other => Err(format!("unknown plan status '{other}'")),
        }
    }
}

/// State of one plan step.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    #[default]
    Pending,
    InProgress,
    Done,
    Failed,
    Skipped,
}

impl PlanStepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            PlanStepStatus::Pending => "pending",
            PlanStepStatus::InProgress => "in_progress",
            PlanStepStatus::Done => "done",
            PlanStepStatus::Failed => "failed",
            PlanStepStatus::Skipped => "skipped",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            PlanStepStatus::Pending => "pending",
            PlanStepStatus::InProgress => "in progress",
            PlanStepStatus::Done => "done",
            PlanStepStatus::Failed => "failed",
            PlanStepStatus::Skipped => "skipped",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            PlanStepStatus::Done | PlanStepStatus::Failed | PlanStepStatus::Skipped
        )
    }
}

impl fmt::Display for PlanStepStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PlanStepStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "pending" => Ok(PlanStepStatus::Pending),
            "in_progress" => Ok(PlanStepStatus::InProgress),
            "done" => Ok(PlanStepStatus::Done),
            "failed" => Ok(PlanStepStatus::Failed),
            "skipped" => Ok(PlanStepStatus::Skipped),
            other => Err(format!("unknown plan step status '{other}'")),
        }
    }
}

/// One ordered step of a plan. Every step states what it touches, why, and
/// how completion is checked.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanStep {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub target_files: Vec<String>,
    pub rationale: String,
    pub done_check: String,
    #[serde(default)]
    pub status: PlanStepStatus,
}

/// A structured plan persisted per session.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Plan {
    pub title: String,
    #[serde(default)]
    pub summary: String,
    pub steps: Vec<PlanStep>,
    #[serde(default)]
    pub status: PlanStatus,
}

impl Plan {
    pub const MAX_STEPS: usize = 30;
    pub const MAX_FILES_PER_STEP: usize = 20;

    /// Validate structure and bounds. Returns safe, user-readable errors.
    pub fn validate(&self) -> Result<(), String> {
        if self.title.trim().is_empty() {
            return Err("plan title must not be empty".into());
        }
        if self.title.chars().count() > 200 {
            return Err("plan title must be at most 200 characters".into());
        }
        if self.summary.chars().count() > 4_000 {
            return Err("plan summary must be at most 4000 characters".into());
        }
        if self.steps.is_empty() {
            return Err("plan must contain at least one step".into());
        }
        if self.steps.len() > Self::MAX_STEPS {
            return Err(format!(
                "plan must contain at most {} steps",
                Self::MAX_STEPS
            ));
        }
        for (index, step) in self.steps.iter().enumerate() {
            let number = index + 1;
            if step.title.trim().is_empty() {
                return Err(format!("step {number} title must not be empty"));
            }
            if step.title.chars().count() > 240 {
                return Err(format!(
                    "step {number} title must be at most 240 characters"
                ));
            }
            if step.rationale.trim().is_empty() {
                return Err(format!("step {number} must include a rationale"));
            }
            if step.done_check.trim().is_empty() {
                return Err(format!("step {number} must include a done-check"));
            }
            if step.target_files.len() > Self::MAX_FILES_PER_STEP {
                return Err(format!(
                    "step {number} lists more than {} target files",
                    Self::MAX_FILES_PER_STEP
                ));
            }
            for file in &step.target_files {
                if file.trim().is_empty() {
                    return Err(format!("step {number} contains an empty target file"));
                }
                let path = std::path::Path::new(file);
                if path.is_absolute()
                    || path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    return Err(format!(
                        "step {number} target file '{file}' must stay inside the project"
                    ));
                }
            }
        }
        Ok(())
    }

    /// True when every step is done or skipped.
    pub fn all_steps_terminal(&self) -> bool {
        self.steps.iter().all(|step| step.status.is_terminal())
    }

    /// Number of steps whose status is done or skipped.
    pub fn completed_steps(&self) -> usize {
        self.steps
            .iter()
            .filter(|step| matches!(step.status, PlanStepStatus::Done | PlanStepStatus::Skipped))
            .count()
    }

    /// First step that is not done or skipped, if any.
    pub fn next_open_step(&self) -> Option<(usize, &PlanStep)> {
        self.steps.iter().enumerate().find(|(_, step)| {
            !matches!(step.status, PlanStepStatus::Done | PlanStepStatus::Skipped)
        })
    }

    /// Render a compact, model- and user-readable plan without private
    /// reasoning. Used in the context builder and the TUI.
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("Plan: {} [{}]\n", self.title, self.status.label()));
        if !self.summary.trim().is_empty() {
            out.push_str(&format!("Summary: {}\n", self.summary.trim()));
        }
        for (index, step) in self.steps.iter().enumerate() {
            out.push_str(&format!(
                "{}. [{}] {}\n",
                index + 1,
                step.status.label(),
                step.title
            ));
            if !step.description.trim().is_empty() {
                out.push_str(&format!("   {}\n", step.description.trim()));
            }
            if !step.target_files.is_empty() {
                out.push_str(&format!("   files: {}\n", step.target_files.join(", ")));
            }
            out.push_str(&format!("   why: {}\n", step.rationale.trim()));
            out.push_str(&format!("   done: {}\n", step.done_check.trim()));
        }
        out
    }
}

/// User or policy answer at the plan gate.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanDecision {
    Approve,
    Edit,
    Reject,
}

impl PlanDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            PlanDecision::Approve => "approve",
            PlanDecision::Edit => "edit",
            PlanDecision::Reject => "reject",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Plan {
        Plan {
            title: "Fix parser".into(),
            summary: "Repair the tokenizer and add a regression test.".into(),
            status: PlanStatus::Proposed,
            steps: vec![
                PlanStep {
                    title: "Inspect parser".into(),
                    description: String::new(),
                    target_files: vec!["src/parser.rs".into()],
                    rationale: "Find the failing token path.".into(),
                    done_check: "Failure cause is recorded.".into(),
                    status: PlanStepStatus::Pending,
                },
                PlanStep {
                    title: "Add regression test".into(),
                    description: String::new(),
                    target_files: vec!["tests/parser.rs".into()],
                    rationale: "Prevent recurrence.".into(),
                    done_check: "The new test fails before the fix and passes after it.".into(),
                    status: PlanStepStatus::Pending,
                },
            ],
        }
    }

    #[test]
    fn plan_roundtrip_and_status_strings() {
        let plan = sample();
        assert!(plan.validate().is_ok());
        let json = serde_json::to_string(&plan).unwrap();
        let back: Plan = serde_json::from_str(&json).unwrap();
        assert_eq!(plan, back);
        for status in [
            PlanStatus::Draft,
            PlanStatus::Proposed,
            PlanStatus::Approved,
            PlanStatus::Rejected,
            PlanStatus::InProgress,
            PlanStatus::Completed,
            PlanStatus::Failed,
        ] {
            assert_eq!(status.as_str().parse::<PlanStatus>().unwrap(), status);
        }
        for status in [
            PlanStepStatus::Pending,
            PlanStepStatus::InProgress,
            PlanStepStatus::Done,
            PlanStepStatus::Failed,
            PlanStepStatus::Skipped,
        ] {
            assert_eq!(status.as_str().parse::<PlanStepStatus>().unwrap(), status);
        }
    }

    #[test]
    fn validation_rejects_empty_steps_escape_paths_and_missing_checks() {
        let mut plan = sample();
        plan.steps.clear();
        assert!(plan.validate().unwrap_err().contains("at least one step"));

        let mut plan = sample();
        plan.steps[0].done_check = " ".into();
        assert!(plan.validate().unwrap_err().contains("done-check"));

        let mut plan = sample();
        plan.steps[0].target_files = vec!["../outside.txt".into()];
        assert!(plan.validate().unwrap_err().contains("inside the project"));

        let mut plan = sample();
        plan.steps[0].rationale.clear();
        assert!(plan.validate().unwrap_err().contains("rationale"));
    }

    #[test]
    fn completed_counts_and_next_step_work() {
        let mut plan = sample();
        assert_eq!(plan.completed_steps(), 0);
        assert_eq!(plan.next_open_step().unwrap().0, 0);
        plan.steps[0].status = PlanStepStatus::Done;
        assert_eq!(plan.completed_steps(), 1);
        assert_eq!(plan.next_open_step().unwrap().0, 1);
        plan.steps[1].status = PlanStepStatus::Skipped;
        assert!(plan.all_steps_terminal());
        assert!(plan.next_open_step().is_none());
        let text = plan.render_text();
        assert!(text.contains("Plan: Fix parser"));
        assert!(text.contains("[done] Inspect parser"));
        assert!(text.contains("done:"));
    }
}
