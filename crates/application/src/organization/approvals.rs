use super::{OrganizationError as Error, OrganizationService, Result};
use crate::{
    approval::{ApprovalRepository, Policy},
    ports::{OrganizationStore, StoreError},
};
use ai_company_domain::approval::PolicyId;
use serde_json::Value;

pub const ACTIONS: &[&str] = &[
    "agent.hired",
    "agent.updated",
    "employment.rehired",
    "employment.reassigned",
    "employment.suspended",
    "employment.resumed",
    "employment.ended",
    "employment.handover",
    "department.created",
    "department.updated",
    "department.archived",
    "department.leader_changed",
    "position.created",
    "position.updated",
    "position.archived",
    "company.reports_reassigned",
];

impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn approval_policies(&self) -> Result<Vec<Value>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let policies = tx.policies().await?;
        self.store.finish(tx).await?;
        Ok(policies.iter().map(Policy::snapshot).collect())
    }

    pub async fn configure_policy(
        &self,
        action: &str,
        name: &str,
        required: bool,
        steps: Vec<String>,
        expected: Option<i32>,
    ) -> Result<Value> {
        let (mut tx, _) = self.owner_transaction().await?;
        if !ACTIONS.contains(&action)
            || name.trim().is_empty()
            || steps.is_empty()
            || steps.iter().any(|s| s.trim().is_empty())
        {
            return Err(Error::InvalidApproval);
        }
        let old = tx.policy(action).await?;
        if old.as_ref().map(|p| p.version) != expected {
            return Err(StoreError::StaleVersion.into());
        }
        let policy = Policy {
            id: old.as_ref().map_or_else(PolicyId::generate, |p| p.id),
            action: action.into(),
            name: name.trim().into(),
            required,
            steps,
            version: expected.unwrap_or(0),
        };
        let saved = tx.save_policy(&policy).await?;
        self.record(
            tx,
            "approval.policy_configured",
            "approval_policy",
            saved.id.into_uuid(),
            old.map(|p| p.snapshot()),
            saved.snapshot(),
        )
        .await?;
        Ok(saved.snapshot())
    }
}
