use crate::repository::{db_error, PgOrganization};
use ai_company_application::{
    approval::{status_name, Application, ApprovalRepository, Event, Policy, Review},
    ports::{Page, StoreError, StoreResult},
};
use ai_company_domain::{
    approval::{ApprovalId, PolicyId, Progress, Status},
    HumanId,
};
use async_trait::async_trait;
use serde_json::Value;
use sqlx::{postgres::PgRow, Row};

fn policy(r: PgRow) -> StoreResult<Policy> {
    Ok(Policy {
        id: PolicyId::from_uuid(r.try_get("id").map_err(db_error)?),
        action: r.try_get("action").map_err(db_error)?,
        name: r.try_get("name").map_err(db_error)?,
        required: r.try_get("required").map_err(db_error)?,
        steps: r.try_get("steps").map_err(db_error)?,
        version: r.try_get("version").map_err(db_error)?,
    })
}

impl PgOrganization<'_> {
    async fn event(&mut self, id: ApprovalId, version: i32, e: Event<'_>) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO approval_events(approval_id,version,actor_id,event,comment,request_id)
            VALUES ($1,$2,$3,$4,$5,$6)",
        )
        .bind(id.into_uuid())
        .bind(version)
        .bind(e.actor.into_uuid())
        .bind(e.name)
        .bind(e.comment)
        .bind(e.request_id)
        .execute(&mut *self.tx)
        .await
        .map_err(db_error)?;
        Ok(())
    }
}

#[async_trait]
impl ApprovalRepository for PgOrganization<'_> {
    async fn apply(
        &mut self,
        execution: ai_company_application::organization::Execution,
    ) -> Result<Value, ai_company_application::organization::OrganizationError> {
        use sqlx::Acquire;
        // 组织变更在保存点内执行，失败时回滚业务数据，外层仍可写入失败事件。
        let child = PgOrganization {
            company: self.company.clone(),
            db: self.db.clone(),
            fulfilled: None,
            tx: self.tx.begin().await.map_err(db_error)?,
        };
        execution.run(child).await
    }
    async fn policy(&mut self, action: &str) -> StoreResult<Option<Policy>> {
        sqlx::query("SELECT * FROM approval_policies WHERE action=$1")
            .bind(action)
            .fetch_optional(&mut *self.tx)
            .await
            .map_err(db_error)?
            .map(policy)
            .transpose()
    }
    async fn policies(&mut self) -> StoreResult<Vec<Policy>> {
        sqlx::query("SELECT * FROM approval_policies ORDER BY action")
            .fetch_all(&mut *self.tx)
            .await
            .map_err(db_error)?
            .into_iter()
            .map(policy)
            .collect()
    }
    async fn save_policy(&mut self, p: &Policy) -> StoreResult<Policy> {
        let row = sqlx::query(
            "INSERT INTO approval_policies(id,action,name,required,steps)
            VALUES($1,$2,$3,$4,$5) ON CONFLICT(action) DO UPDATE SET name=$3,required=$4,steps=$5,
            version=approval_policies.version+1,updated_at=clock_timestamp()
            WHERE approval_policies.version=$6 RETURNING *",
        )
        .bind(p.id.into_uuid())
        .bind(&p.action)
        .bind(&p.name)
        .bind(p.required)
        .bind(&p.steps)
        .bind(p.version)
        .fetch_optional(&mut *self.tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        policy(row)
    }
    async fn submit(&mut self, a: &Application, p: &Policy, e: Event<'_>) -> StoreResult<()> {
        sqlx::query("INSERT INTO approval_requests(id,applicant_id,policy_id,policy_snapshot,action,payload,title,reason,total)
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(a.id.into_uuid()).bind(a.applicant.into_uuid()).bind(p.id.into_uuid()).bind(p.snapshot())
            .bind(&p.action).bind(&a.payload).bind(&a.title).bind(&a.reason).bind(p.steps.len() as i32)
            .execute(&mut *self.tx).await.map_err(db_error)?;
        sqlx::query(
            "INSERT INTO approval_steps(approval_id,ordinal,name,reviewer_id)
            SELECT $1,n,label,$2 FROM unnest($3::text[]) WITH ORDINALITY AS steps(label,n)",
        )
        .bind(a.id.into_uuid())
        .bind(e.actor.into_uuid())
        .bind(&p.steps)
        .execute(&mut *self.tx)
        .await
        .map_err(db_error)?;
        self.event(a.id, 1, e).await
    }
    async fn review(&mut self, id: ApprovalId) -> StoreResult<Option<Review>> {
        let Some(r)=sqlx::query("SELECT a.*,s.reviewer_id FROM approval_requests a
            JOIN approval_steps s ON s.approval_id=a.id AND s.ordinal=a.step WHERE a.id=$1 FOR UPDATE OF a")
            .bind(id.into_uuid()).fetch_optional(&mut *self.tx).await.map_err(db_error)? else{return Ok(None)};
        use Status::*;
        let status = match r.try_get("status").map_err(db_error)? {
            "pending" => Pending,
            "approved" => Approved,
            "rejected" => Rejected,
            "withdrawn" => Withdrawn,
            "cancelled" => Cancelled,
            "executing" => Executing,
            "executed" => Executed,
            "failed" => Failed,
            _ => return Err(StoreError::Constraint("approval status".into())),
        };
        Ok(Some(Review {
            id,
            applicant: HumanId::from_uuid(r.try_get("applicant_id").map_err(db_error)?),
            reviewer: HumanId::from_uuid(r.try_get("reviewer_id").map_err(db_error)?),
            progress: Progress {
                status,
                step: r.try_get("step").map_err(db_error)?,
                total: r.try_get("total").map_err(db_error)?,
            },
            version: r.try_get("version").map_err(db_error)?,
            action: r.try_get("action").map_err(db_error)?,
            payload: r.try_get("payload").map_err(db_error)?,
        }))
    }
    async fn advance(
        &mut self,
        old: &Review,
        next: Progress,
        e: Event<'_>,
        result: Option<Value>,
    ) -> StoreResult<()> {
        let version=sqlx::query_scalar("UPDATE approval_requests SET status=$1,step=$2,result=$3,
             version=version+1,updated_at=clock_timestamp() WHERE id=$4 AND version=$5 RETURNING version")
            .bind(status_name(next.status)).bind(next.step).bind(result).bind(old.id.into_uuid()).bind(old.version)
            .fetch_optional(&mut *self.tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        if matches!(e.name, "approve" | "reject") {
            sqlx::query("UPDATE approval_steps SET decision=$1,comment=$2,decided_at=clock_timestamp()
                WHERE approval_id=$3 AND ordinal=$4 AND reviewer_id=$5 AND decision IS NULL RETURNING ordinal")
                .bind(e.name).bind(e.comment).bind(old.id.into_uuid()).bind(old.progress.step).bind(e.actor.into_uuid())
                .fetch_one(&mut *self.tx).await.map_err(db_error)?;
        }
        self.event(old.id, version, e).await
    }
    async fn detail(&mut self, id: ApprovalId) -> StoreResult<Option<Value>> {
        sqlx::query_scalar("SELECT to_jsonb(a) || jsonb_build_object(
            'steps',(SELECT jsonb_agg(s ORDER BY s.ordinal) FROM approval_steps s WHERE s.approval_id=a.id),
            'events',(SELECT jsonb_agg(e ORDER BY e.version) FROM approval_events e WHERE e.approval_id=a.id))
            FROM approval_requests a WHERE id=$1")
            .bind(id.into_uuid()).fetch_optional(&mut *self.tx).await.map_err(db_error)
    }
    async fn requests(&mut self, status: Option<&str>, page: Page) -> StoreResult<Vec<Value>> {
        sqlx::query_scalar("SELECT to_jsonb(a) - 'payload' - 'policy_snapshot' - 'result' FROM approval_requests a
            WHERE ($1::text IS NULL OR a.status=$1) ORDER BY a.created_at DESC,a.id LIMIT $2 OFFSET $3")
            .bind(status).bind(i64::from(page.limit)).bind(i64::from(page.offset))
            .fetch_all(&mut *self.tx).await.map_err(db_error)
    }
}
