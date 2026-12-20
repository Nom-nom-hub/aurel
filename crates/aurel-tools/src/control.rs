//! Control tools handled by the agent loop: plan submission and step updates.
//!
//! These tools never touch the workspace. They exist so the model can express a
//! structured plan and per-step status changes through validated JSON.

use crate::{definition, Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use aurel_protocol::{PermissionClass, ToolDefinition};
use serde_json::{json, Value};

/// Submit a structured plan for the harness to persist and gate.
#[derive(Debug, Default, Clone, Copy)]
pub struct SubmitPlanTool;

#[async_trait]
impl Tool for SubmitPlanTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "submit_plan",
            "Submit a structured plan. Use this instead of prose when asked to plan or when a change needs several steps. Each step lists target files, a rationale, and a done-check. In plan mode the harness asks the user to approve the plan before any write or command.",
            json!({
                "type": "object",
                "properties": {
                    "title": {"type": "string", "description": "Short plan title."},
                    "summary": {"type": "string", "description": "Optional short summary of the approach."},
                    "steps": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 30,
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string", "description": "Step name."},
                                "description": {"type": "string", "description": "Optional detail."},
                                "target_files": {
                                    "type": "array",
                                    "items": {"type": "string"},
                                    "description": "Project-relative files this step will touch."
                                },
                                "rationale": {"type": "string", "description": "Why this step is needed."},
                                "done_check": {"type": "string", "description": "How completion will be verified."}
                            },
                            "required": ["title", "target_files", "rationale", "done_check"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["title", "steps"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, _args: &Value) -> String {
        "Submit plan".into()
    }

    fn risk(&self, _args: &Value) -> String {
        "Records plan metadata only; no project files change.".into()
    }

    fn is_control(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Err(ToolError::InvalidArguments(
            "submit_plan is handled by the agent loop and cannot run directly".into(),
        ))
    }
}

/// Mark one plan step in progress, done, failed, or skipped.
#[derive(Debug, Default, Clone, Copy)]
pub struct UpdatePlanStepTool;

#[async_trait]
impl Tool for UpdatePlanStepTool {
    fn definition(&self) -> ToolDefinition {
        definition(
            "update_plan_step",
            "Update the status of one step in the active plan. Call it when starting or finishing a step. Finishing a step records a checkpoint.",
            json!({
                "type": "object",
                "properties": {
                    "step": {"type": "integer", "minimum": 1, "description": "1-based step number."},
                    "status": {
                        "type": "string",
                        "enum": ["in_progress", "done", "failed", "skipped"],
                        "description": "New status for the step."
                    },
                    "note": {"type": "string", "description": "Optional short evidence note."}
                },
                "required": ["step", "status"],
                "additionalProperties": false
            }),
        )
    }

    fn required_permissions(&self, _args: &Value) -> Vec<PermissionClass> {
        vec![PermissionClass::ReadProject]
    }

    fn summarize(&self, args: &Value) -> String {
        let step = args.get("step").and_then(Value::as_u64).unwrap_or(0);
        let status = args.get("status").and_then(Value::as_str).unwrap_or("?");
        format!("Update plan step {step} to {status}")
    }

    fn risk(&self, _args: &Value) -> String {
        "Updates plan progress metadata only; no project files change.".into()
    }

    fn is_control(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Err(ToolError::InvalidArguments(
            "update_plan_step is handled by the agent loop and cannot run directly".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolRegistry;
    use serde_json::json;

    #[test]
    fn control_tools_declare_read_only_metadata_permission_and_schema() {
        let registry = ToolRegistry::with_builtin_tools();
        let submit = registry.get("submit_plan").unwrap();
        let def = submit.definition();
        assert_eq!(def.parameters["required"], json!(["title", "steps"]));
        assert_eq!(def.parameters["additionalProperties"], false);
        let step_required = &def.parameters["properties"]["steps"]["items"]["required"];
        assert_eq!(
            step_required,
            &json!(["title", "target_files", "rationale", "done_check"])
        );
        assert_eq!(
            submit.required_permissions(&json!({})),
            vec![PermissionClass::ReadProject]
        );
        assert!(submit.is_control());
        assert!(submit.risk(&json!({})).contains("plan metadata"));

        let update = registry.get("update_plan_step").unwrap();
        let def = update.definition();
        assert_eq!(def.parameters["required"], json!(["step", "status"]));
        assert_eq!(
            def.parameters["properties"]["status"]["enum"],
            json!(["in_progress", "done", "failed", "skipped"])
        );
        assert!(update.is_control());
        assert_eq!(
            update.summarize(&json!({"step": 2, "status": "done"})),
            "Update plan step 2 to done"
        );
    }

    #[tokio::test]
    async fn direct_execution_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(dir.path(), 1024, tokio_util::sync::CancellationToken::new());
        let err = SubmitPlanTool.execute(json!({}), &ctx).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        let err = UpdatePlanStepTool
            .execute(json!({}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));
    }
}
