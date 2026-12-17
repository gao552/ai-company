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
use crate::approval::{Application, Event, Review};
use ai_company_domain::approval::{ApprovalId, Decision};
use serde_json::json;

async fn locked(tx: &mut impl ApprovalRepository, id: ApprovalId, version: i32) -> Result<Review> {
    let review = tx.review(id).await?.ok_or(Error::ApprovalNotFound)?;
    if review.version != version {
        return Err(StoreError::StaleVersion.into());
    }
    Ok(review)
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    fn approval_event<'a>(
        &self,
        name: &'static str,
        comment: &'a str,
        request_id: uuid::Uuid,
    ) -> Event<'a> {
        Event {
            actor: self.human,
            request_id,
            name,
            comment,
        }
    }

    pub async fn submit_approval(
        &self,
        action: &str,
        title: &str,
        reason: &str,
        payload: Value,
    ) -> Result<Value> {
        let (mut tx, _) = self.owner_transaction().await?;
        let policy = tx.policy(action).await?.ok_or(Error::ApprovalNotFound)?;
        if title.trim().is_empty() || reason.trim().is_empty() || !payload.is_object() {
            return Err(Error::InvalidApproval);
        }
        super::execution::parse(action, payload.clone())?;
        let id = ApprovalId::generate();
        let app = Application {
            id,
            title: title.trim().into(),
            reason: reason.into(),
            payload,
            applicant: self.human,
        };
        tx.submit(
            &app,
            &policy,
            self.approval_event("submit", reason, self.store.request_id()),
        )
        .await?;
        let detail = tx.detail(id).await?.ok_or(Error::ApprovalNotFound)?;
        self.record(
            tx,
            "approval.submitted",
            "approval",
            id.into_uuid(),
            None,
            json!({"action":action,"status":"pending","version":1}),
        )
        .await?;
        Ok(detail)
    }

    pub async fn withdraw_approval(
        &self,
        id: ApprovalId,
        version: i32,
        comment: &str,
    ) -> Result<Value> {
        self.decide(id, version, Decision::Withdraw, comment).await
    }

    pub async fn cancel_approval(
        &self,
        id: ApprovalId,
        version: i32,
        comment: &str,
    ) -> Result<Value> {
        self.decide(id, version, Decision::Cancel, comment).await
    }

    pub async fn review_approval(
        &self,
        id: ApprovalId,
        version: i32,
        approve: bool,
        comment: &str,
    ) -> Result<Value> {
        let decision = if approve {
            Decision::Approve
        } else {
            Decision::Reject
        };
        self.decide(id, version, decision, comment).await
    }

    async fn decide(
        &self,
        id: ApprovalId,
        version: i32,
        decision: Decision,
        comment: &str,
    ) -> Result<Value> {
        let (mut tx, _) = self.owner_transaction().await?;
        let review = locked(&mut tx, id, version).await?;
        let event = match decision {
            Decision::Withdraw if review.applicant == self.human => "withdraw",
            Decision::Cancel => "cancel",
            Decision::Approve if review.reviewer == self.human => "approve",
            Decision::Reject if review.reviewer == self.human => "reject",
            _ => return Err(Error::Forbidden),
        };
        let next = review
            .progress
            .next(decision)
            .ok_or(Error::InvalidTransition)?;
        tx.advance(
            &review,
            next,
            self.approval_event(event, comment, self.store.request_id()),
            None,
        )
        .await?;
        let detail = tx.detail(id).await?.ok_or(Error::ApprovalNotFound)?;
        self.record(tx,"approval.decision","approval",id.into_uuid(),
            Some(json!({"step":review.progress.step,"version":version,"status":"pending"})),
            json!({"step":next.step,"version":version+1,"status":detail["status"],"decision":event})).await?;
        Ok(detail)
    }
}
impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn execute_approval(&self, id: ApprovalId, version: i32) -> Result<Value> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut review = locked(&mut tx, id, version).await?;
        if review.reviewer != self.human {
            return Err(Error::Forbidden);
        }
        let running = review
            .progress
            .next(Decision::Execute)
            .ok_or(Error::InvalidTransition)?;
        let request_id = self.store.request_id();
        tx.advance(
            &review,
            running,
            self.approval_event("execute", "", request_id),
            None,
        )
        .await?;
        let result = tx
            .apply(super::Execution {
                human: self.human,
                request_id,
                action: review.action.clone(),
                payload: review.payload.clone(),
            })
            .await;
        let (decision, event, body) = match result {
            Ok(data) => (Decision::Succeed, "executed", data),
            Err(
                err @ (Error::Store(StoreError::Database(_))
                | Error::Store(StoreError::MissingTransaction)
                | Error::Forbidden),
            ) => return Err(err),
            Err(err) => (Decision::Fail, "failed", json!({"error":err.to_string()})),
        };
        let before = json!({"status":crate::approval::status_name(review.progress.status),"version":version});
        review.progress = running;
        review.version += 1;
        let next = running.next(decision).ok_or(Error::InvalidTransition)?;
        let failure = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        tx.advance(
            &review,
            next,
            self.approval_event(event, &failure, request_id),
            Some(body),
        )
        .await?;
        let detail = tx.detail(id).await?.ok_or(Error::ApprovalNotFound)?;
        self.record(
            tx,
            "approval.execution",
            "approval",
            id.into_uuid(),
            Some(before),
            json!({"status":event,"version":detail["version"]}),
        )
        .await?;
        Ok(detail)
    }
}
// 检查复合操作涵盖的变更，避免通过批量调配或交接绕过单项限制。
pub(super) async fn check_direct(
    tx: &mut impl ApprovalRepository,
    action: &str,
    after: &Value,
) -> Result<()> {
    if !ACTIONS.contains(&action) && action != "employment.manager_changed" {
        return Ok(());
    }
    let mut keys = vec![action];
    match action {
        "employment.manager_changed" | "company.reports_reassigned" => {
            keys.push("employment.reassigned")
        }
        "employment.handover" => {
            keys.extend(["employment.reassigned", "company.reports_reassigned"]);
            if !after["department"].is_null() {
                keys.push("department.leader_changed");
            }
            match after["employments"][0]["status"].as_str() {
                Some("ended") => keys.push("employment.ended"),
                Some("suspended") => keys.push("employment.suspended"),
                _ => {}
            }
        }
        _ => {}
    }
    for key in keys {
        if tx.policy(key).await?.is_some_and(|p| p.required) {
            return Err(Error::ApprovalRequired);
        }
    }
    Ok(())
}
impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn approval_detail(&self, id: ApprovalId) -> Result<Value> {
        let (mut tx, _) = self.owner_transaction().await?;
        let detail = tx.detail(id).await?.ok_or(Error::ApprovalNotFound)?;
        self.store.finish(tx).await?;
        Ok(detail)
    }

    pub async fn approval_requests(
        &self,
        status: Option<&str>,
        page: crate::ports::Page,
    ) -> Result<Vec<Value>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let rows = tx.requests(status, page).await?;
        self.store.finish(tx).await?;
        Ok(rows)
    }
}
