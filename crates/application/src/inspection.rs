//! An employee may inspect current work even when no model turn is scheduled.
//! Inspecting a version does not confer any task-transition authority.
use crate::employee::Result;
use ai_company_domain::EmploymentId;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenInspection {
    pub task_id: Uuid,
    pub snapshot: Option<Uuid>,
}

#[async_trait]
pub trait InspectionStore: Send + Sync {
    async fn inspectable_work(&self, manager: EmploymentId, offset: u32) -> Result<Value>;
    async fn inspect_work(&self, manager: EmploymentId, input: OpenInspection) -> Result<Value>;
    async fn inspection_feedback(
        &self,
        manager: EmploymentId,
        inspection: Uuid,
        feedback: &str,
    ) -> Result<()>;
}

/// HTTP callers cannot use a workspace handle or a global object identifier
/// as evidence of ownership. Only the harness can capture a local file.
pub fn external_decision(
    job: &crate::runtime::Job,
    raw: &Value,
) -> Option<(crate::runtime::Outcome, String)> {
    if matches!(
        raw["action"].as_str(),
        Some("show_progress" | "request_inspection")
    ) && !raw["outputs"]
        .as_object()?
        .values()
        .all(|v| v.is_string() || v.is_i64())
    {
        return None;
    }
    // The direct employee endpoint has no independent reviewer. It must not
    // publish a proposal by bypassing the reviewed runtime dispatch.
    crate::action::decision(job, &raw.to_string())
        .filter(|(outcome, progress)| !job.needs_publication_review(*outcome, progress))
}
