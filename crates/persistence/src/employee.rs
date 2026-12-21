use crate::{repository::db_error, Database};
use ai_company_application::{
    employee::{
        Colleague, EmployeeCredentialStore, EmployeePrincipal, EmployeeToolError, HiringRequest,
        HiringRequestDraft, HiringRequestStatus, HiringRequestStore, Result, RosterStore,
    },
    ports::{Page, StoreResult},
};
use ai_company_domain::{
    identity::TaskId, AgentId, DepartmentId, EmploymentId, HumanId, PositionId,
};
use async_trait::async_trait;
use rand::{rngs::OsRng, RngCore};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{postgres::PgRow, Postgres, Row, Transaction};
use uuid::Uuid;

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub(super) async fn require_owner(
    tx: &mut Transaction<'_, Postgres>,
    owner: HumanId,
) -> Result<()> {
    sqlx::query(
        "SELECT h.id FROM companies c JOIN human_principals h ON h.id=c.owner_id
        WHERE h.id=$1 AND h.status='active' AND c.status='active' FOR SHARE",
    )
    .bind(owner.into_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(EmployeeToolError::Forbidden)?;
    Ok(())
}

async fn active_employment(
    tx: &mut Transaction<'_, Postgres>,
    actor: EmploymentId,
) -> Result<(Uuid, Option<Uuid>)> {
    let row: (Uuid, Option<Uuid>) = sqlx::query_as(
        "SELECT agent_id, manager_employment_id
        FROM employments WHERE id=$1 AND status='active' FOR SHARE",
    )
    .bind(actor.into_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(EmployeeToolError::Forbidden)?;
    Ok(row)
}

fn decode_hiring(row: PgRow) -> HiringRequest {
    let status_str: &str = row.get("status");
    HiringRequest {
        id: row.get("id"),
        requester_employment_id: row
            .get::<Option<Uuid>, _>("requester_employment_id")
            .map(EmploymentId::from_uuid),
        owner_id: row.get("owner_id"),
        lead_department_id: row.get("lead_department_id"),
        candidate_name: row.get("candidate_name"),
        related_task_id: row
            .get::<Option<Uuid>, _>("related_task_id")
            .map(TaskId::from_uuid),
        role_title: row.get("role_title"),
        responsibilities: row.get("responsibilities"),
        requesting_department_id: row.get("requesting_department_id"),
        origin: row.get("origin"),
        skills_required: row.get("skills_required"),
        reason: row.get("reason"),
        status: HiringRequestStatus::parse(status_str).expect("hiring_requests status constraint"),
        version: row.get("version"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

pub(crate) async fn issue_token_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: HumanId,
    request_id: Uuid,
    employment: EmploymentId,
    ttl_seconds: i64,
) -> StoreResult<Option<String>> {
    let exists =
        sqlx::query("SELECT id FROM employments WHERE id=$1 AND status='active' FOR SHARE")
            .bind(employment.into_uuid())
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
    if exists.is_none() {
        return Ok(None);
    }
    let mut random = [0u8; 32];
    OsRng.fill_bytes(&mut random);
    let token = hex::encode(random);
    sqlx::query(
        "INSERT INTO employee_credentials(employment_id, secret_hash, expires_at)
        VALUES ($1, $2, clock_timestamp() + make_interval(secs => $3::double precision))",
    )
    .bind(employment.into_uuid())
    .bind(digest(&token))
    .bind(ttl_seconds as f64)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    credential_audit(
        tx,
        owner,
        request_id,
        employment,
        "employee_token.issued",
        json!({"ttl_seconds":ttl_seconds}),
    )
    .await?;
    Ok(Some(token))
}

pub(crate) async fn revoke_tokens_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: HumanId,
    request_id: Uuid,
    employment: EmploymentId,
) -> StoreResult<bool> {
    let exists = sqlx::query("SELECT id FROM employments WHERE id=$1")
        .bind(employment.into_uuid())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?;
    if exists.is_none() {
        return Ok(false);
    }
    let result = sqlx::query(
        "UPDATE employee_credentials SET revoked_at = clock_timestamp()
        WHERE employment_id = $1 AND revoked_at IS NULL",
    )
    .bind(employment.into_uuid())
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    credential_audit(
        tx,
        owner,
        request_id,
        employment,
        "employee_token.revoked",
        json!({"count":result.rows_affected()}),
    )
    .await?;
    Ok(true)
}

async fn credential_audit(
    tx: &mut Transaction<'_, Postgres>,
    owner: HumanId,
    request_id: Uuid,
    employment: EmploymentId,
    action: &str,
    detail: serde_json::Value,
) -> StoreResult<()> {
    sqlx::query("INSERT INTO audit_records(actor_type,actor_human_id,action,target_type,target_id,after,request_id)
        VALUES ('human',$1,$2,'employment',$3,$4,$5)")
        .bind(owner.into_uuid()).bind(action).bind(employment.into_uuid()).bind(detail).bind(request_id)
        .execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

pub(crate) async fn list_hiring_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    status: Option<HiringRequestStatus>,
    page: Page,
) -> StoreResult<Vec<HiringRequest>> {
    let rows = sqlx::query(
        "SELECT * FROM hiring_requests
        WHERE ($1::text IS NULL OR status = $1)
        ORDER BY created_at DESC, id DESC
        LIMIT $2 OFFSET $3",
    )
    .bind(status.map(HiringRequestStatus::as_str))
    .bind(i64::from(page.limit))
    .bind(i64::from(page.offset))
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(rows.into_iter().map(decode_hiring).collect())
}

pub(crate) async fn resolve_hiring_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    owner: HumanId,
    id: Uuid,
    expected: i32,
    status: HiringRequestStatus,
    request_id: Uuid,
) -> Result<HiringRequest> {
    if expected <= 0 || status == HiringRequestStatus::Pending {
        return Err(EmployeeToolError::Invalid);
    }
    let old = sqlx::query("SELECT * FROM hiring_requests WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .map(decode_hiring)
        .ok_or(EmployeeToolError::NotFound)?;
    if old.version != expected
        || old.status != HiringRequestStatus::Pending
        || (old.owner_id.is_some() && status != HiringRequestStatus::Fulfilled)
    {
        return Err(EmployeeToolError::Conflict);
    }
    if status == HiringRequestStatus::Fulfilled {
        let incomplete: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM hiring_requests h LEFT JOIN onboarding_status r ON h.id=r.request_id
             WHERE h.id=$1 AND (r.request_id IS NOT NULL OR h.origin IN ('concept','daily')) AND NOT EXISTS (SELECT 1 FROM employments e
             WHERE e.id=r.employment_id AND e.position_id=r.position_id AND e.status='active'
             AND r.ready AND (e.manager_employment_id=h.requester_employment_id
               OR (h.owner_id IS NOT NULL AND EXISTS(SELECT FROM departments d
                 WHERE d.id=h.lead_department_id AND d.leader_employment_id=e.id)))))",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if incomplete {
            return Err(EmployeeToolError::Conflict);
        }
    }
    let updated = sqlx::query(
        "UPDATE hiring_requests
        SET status = $3, version = version + 1, updated_at = now()
        WHERE id = $1 AND version = $2 AND status = 'pending'
        RETURNING *",
    )
    .bind(id)
    .bind(expected)
    .bind(status.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .map(decode_hiring)
    .ok_or(EmployeeToolError::Conflict)?;
    sqlx::query(
        "INSERT INTO audit_records(actor_type, actor_human_id, action, target_type, target_id, before, after, request_id)
        VALUES ('human', $1, 'hiring_request.resolved', 'hiring_request', $2, $3, $4, $5)",
    )
    .bind(owner.into_uuid())
    .bind(id)
    .bind(json!({"status": old.status.as_str(), "version": old.version}))
    .bind(json!({"status": updated.status.as_str(), "version": updated.version}))
    .bind(request_id)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(updated)
}

#[async_trait]
impl EmployeeCredentialStore for Database {
    async fn authenticate_employee(&self, token: &str) -> StoreResult<Option<EmployeePrincipal>> {
        let row: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
            "SELECT e.agent_id, e.id, c.id
            FROM employee_credentials c
            JOIN employments e ON e.id = c.employment_id
            WHERE c.secret_hash = $1
              AND c.revoked_at IS NULL
              AND c.expires_at > clock_timestamp()
              AND e.status = 'active'",
        )
        .bind(digest(token))
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        Ok(
            row.map(|(agent, employment, credential)| EmployeePrincipal {
                agent: AgentId::from_uuid(agent),
                employment: EmploymentId::from_uuid(employment),
                credential,
            }),
        )
    }

    async fn issue_employee_token(
        &self,
        owner: HumanId,
        employment: EmploymentId,
        ttl_seconds: i64,
    ) -> Result<String> {
        if !(1..=86_400 * 30).contains(&ttl_seconds) {
            return Err(EmployeeToolError::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        require_owner(&mut tx, owner).await?;
        let Some(token) =
            issue_token_in_tx(&mut tx, owner, Uuid::new_v4(), employment, ttl_seconds).await?
        else {
            return Err(EmployeeToolError::NotFound);
        };
        tx.commit().await.map_err(db_error)?;
        Ok(token)
    }

    async fn revoke_employee_tokens(&self, owner: HumanId, employment: EmploymentId) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        require_owner(&mut tx, owner).await?;
        if !revoke_tokens_in_tx(&mut tx, owner, Uuid::new_v4(), employment).await? {
            return Err(EmployeeToolError::NotFound);
        }
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}

#[async_trait]
impl RosterStore for Database {
    async fn roster(&self, actor: EmploymentId) -> Result<Vec<Colleague>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (_, my_manager) = active_employment(&mut tx, actor).await?;
        let rows = sqlx::query(
            "SELECT e.id AS employment_id, e.agent_id, a.name,
                    e.department_id, d.name AS department_name,
                    e.position_id, p.title AS position_title,
                    e.manager_employment_id
            FROM employments e
            JOIN agents a ON a.id = e.agent_id
            JOIN departments d ON d.id = e.department_id
            JOIN positions p ON p.id = e.position_id
            WHERE e.status = 'active'
            ORDER BY d.name, p.title, a.name, e.id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let id: Uuid = r.get("employment_id");
                let mgr: Option<Uuid> = r.get("manager_employment_id");
                Colleague {
                    employment_id: EmploymentId::from_uuid(id),
                    agent_id: AgentId::from_uuid(r.get("agent_id")),
                    name: r.get("name"),
                    department_id: DepartmentId::from_uuid(r.get("department_id")),
                    department: r.get("department_name"),
                    position_id: PositionId::from_uuid(r.get("position_id")),
                    position: r.get("position_title"),
                    manager_employment_id: mgr.map(EmploymentId::from_uuid),
                    is_direct_report: mgr == Some(actor.into_uuid()),
                    is_manager: my_manager == Some(id),
                }
            })
            .collect())
    }
}

#[async_trait]
impl HiringRequestStore for Database {
    async fn submit_hiring_request(
        &self,
        actor: EmploymentId,
        draft: HiringRequestDraft<'_>,
    ) -> Result<HiringRequest> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (agent_id, _) = active_employment(&mut tx, actor).await?;
        if let Some(task_id) = draft.related_task_id {
            let visible = sqlx::query(
                "SELECT t.id FROM tasks t LEFT JOIN tasks p ON p.id = t.parent_id
                WHERE t.id = $1 AND $2 IN (t.assignee, t.candidate, p.assignee)",
            )
            .bind(task_id.into_uuid())
            .bind(actor.into_uuid())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
            if visible.is_none() {
                return Err(EmployeeToolError::NotFound);
            }
        }
        let id = Uuid::new_v4();
        if let Some(key) = draft.key {
            let mut payload = json!([
                "hiring",
                draft.related_task_id.map(TaskId::into_uuid),
                draft.role_title,
                draft.skills_required,
                draft.reason
            ]);
            if let Some(duties) = draft.responsibilities {
                payload.as_array_mut().unwrap().push(json!(duties));
            }
            if let Some(existing) = crate::repository::reserve_tool(
                &mut tx,
                "employment",
                actor.into_uuid(),
                key,
                payload,
                id,
            )
            .await?
            {
                return sqlx::query(
                    "SELECT * FROM hiring_requests WHERE id=$1 AND requester_employment_id=$2",
                )
                .bind(existing)
                .bind(actor.into_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .map(decode_hiring)
                .ok_or(EmployeeToolError::NotFound);
            }
        }
        let req = insert_hiring(&mut tx, id, actor, agent_id, draft, "employee").await?;
        tx.commit().await.map_err(db_error)?;
        Ok(req)
    }

    async fn list_hiring_requests(
        &self,
        owner: HumanId,
        status: Option<HiringRequestStatus>,
        page: Page,
    ) -> Result<Vec<HiringRequest>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        require_owner(&mut tx, owner).await?;
        let rows = list_hiring_in_tx(&mut tx, status, page).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(rows)
    }

    async fn list_employee_hiring_requests(
        &self,
        actor: EmploymentId,
        page: Page,
    ) -> Result<Vec<HiringRequest>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        active_employment(&mut tx, actor).await?;
        let rows = sqlx::query(
            "SELECT * FROM hiring_requests
            WHERE requester_employment_id = $1
            ORDER BY created_at DESC, id DESC
            LIMIT $2 OFFSET $3",
        )
        .bind(actor.into_uuid())
        .bind(i64::from(page.limit))
        .bind(i64::from(page.offset))
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(rows.into_iter().map(decode_hiring).collect())
    }

    async fn resolve_hiring_request(
        &self,
        owner: HumanId,
        id: Uuid,
        expected: i32,
        status: HiringRequestStatus,
    ) -> Result<HiringRequest> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        require_owner(&mut tx, owner).await?;
        let updated =
            resolve_hiring_in_tx(&mut tx, owner, id, expected, status, Uuid::new_v4()).await?;
        tx.commit().await.map_err(db_error)?;
        if status == HiringRequestStatus::Fulfilled {
            self.import_training(Some(id)).await;
        }
        Ok(updated)
    }
}

pub(super) async fn request_staff(
    tx: &mut Transaction<'_, Postgres>,
    job: &ai_company_application::runtime::Job,
    role: &ai_company_application::employee::RoleDefinition,
) -> StoreResult<&'static str> {
    // Serialize requests from two independent work slots of the same manager.
    let host = job.employment.into_uuid();
    let (agent, department, origin): (Uuid, Uuid, String) = sqlx::query_as(
        "SELECT s.agent_id,s.department_id,s.origin FROM recruitment_scope s
         JOIN employments e ON e.id=s.requester JOIN departments d ON d.id=s.department_id
         WHERE s.job=$1 AND s.requester=$2 FOR UPDATE OF e FOR SHARE OF d",
    )
    .bind(job.id)
    .bind(host)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(ai_company_application::ports::StoreError::StaleVersion)?;
    let duplicate: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM hiring_requests
        WHERE requester_employment_id=$1 AND requesting_department_id=$2 AND related_task_id IS NULL
          AND lower(role_title)=lower($3) AND status='pending')",
    )
    .bind(host)
    .bind(department)
    .bind(role.role_title.trim())
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if duplicate {
        return Ok("同岗位已有待处理的申请。");
    }
    insert_hiring(
        tx,
        Uuid::new_v4(),
        job.employment,
        agent,
        HiringRequestDraft {
            key: None,
            related_task_id: None,
            role_title: &role.role_title,
            responsibilities: Some(&role.responsibilities),
            skills_required: &role.skills_required,
            reason: &role.reason,
        },
        &origin,
    )
    .await?;
    Ok("已提交用人申请，等待所有者审批。")
}

pub(super) async fn insert_hiring(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    actor: EmploymentId,
    agent_id: Uuid,
    draft: HiringRequestDraft<'_>,
    origin: &str,
) -> StoreResult<HiringRequest> {
    let row = sqlx::query(
            "INSERT INTO hiring_requests(id,requester_employment_id, related_task_id, role_title, skills_required, reason,
                responsibilities,requesting_department_id,origin)
            SELECT $6, id, $2, $3, $4, $5, $7,department_id,$8
            FROM employments WHERE id=$1 AND status='active'
            RETURNING *",
        )
        .bind(actor.into_uuid())
        .bind(draft.related_task_id.map(TaskId::into_uuid))
        .bind(draft.role_title.trim())
        .bind(draft.skills_required.trim())
        .bind(draft.reason.trim()).bind(id).bind(draft.responsibilities.map(str::trim)).bind(origin)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
    let req = decode_hiring(row);
    sqlx::query(
            "INSERT INTO audit_records(actor_type, actor_agent_id, action, target_type, target_id, after, reason)
            VALUES ('agent', $1, 'hiring_request.submitted', 'hiring_request', $2, $3, $4)",
        )
        .bind(agent_id)
        .bind(req.id)
        .bind(json!({
            "requester_employment_id": actor.to_string(),
            "related_task_id": req.related_task_id.map(|t| t.to_string()),
            "role_title": req.role_title,
            "responsibilities": req.responsibilities,
            "requesting_department_id": req.requesting_department_id,
            "origin": req.origin,
            "skills_required": req.skills_required,
            "status": req.status.as_str(),
            "version": req.version,
        }))
        .bind(&req.reason)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(req)
}

#[async_trait]
impl ai_company_application::employee::FoundingStore for Database {
    async fn reserve_leadership(
        &self,
        owner: HumanId,
        plan: ai_company_application::employee::FoundingPlan,
    ) -> Result<()> {
        if !plan.valid() {
            return Err(EmployeeToolError::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        sqlx::query("SELECT id FROM companies FOR UPDATE")
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        require_owner(&mut tx, owner).await?;
        let existing: i64 =
            sqlx::query_scalar("SELECT count(*) FROM hiring_requests WHERE owner_id IS NOT NULL")
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?;
        if existing != 0 && existing != plan.seats.len() as i64 {
            return Err(EmployeeToolError::Conflict);
        }
        let root = plan.seats[0].dept;
        for seat in plan.seats {
            if existing != 0 {
                // Replay only the exact same approved set after a lost response.
                sqlx::query("SELECT h.id FROM hiring_requests h JOIN role_training r ON h.id=r.request_id
                    WHERE h.id=$1 AND h.owner_id=$2 AND h.lead_department_id=$3 AND r.position_id=$4
                    AND h.candidate_name=$5 AND EXISTS(SELECT FROM departments WHERE id=$6 AND parent_id IS NULL)")
                    .bind(seat.id).bind(owner.into_uuid()).bind(seat.dept).bind(seat.position).bind(seat.name.trim()).bind(root)
                    .fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(EmployeeToolError::Conflict)?;
                continue;
            }
            sqlx::query("INSERT INTO hiring_requests(id,owner_id,lead_department_id,candidate_name,
                        role_title,skills_required,reason,responsibilities,origin)
                SELECT $1,$2,d.id,$5,p.title,coalesce(nullif(p.responsibilities->>0,''),p.title),'组建公司管理团队',
                     coalesce(nullif(p.responsibilities->>0,''),p.title),'founding'
                FROM departments d CROSS JOIN positions p WHERE d.id=$3 AND p.id=$4
                  AND p.status='active' AND d.status='active' AND d.leader_employment_id IS NULL
                  AND ((d.id=$6 AND d.parent_id IS NULL) OR d.parent_id=$6)
                  AND NOT EXISTS(SELECT FROM employments)
                  AND NOT EXISTS(SELECT FROM role_training WHERE position_id=p.id)
                ON CONFLICT DO NOTHING RETURNING id")
                .bind(seat.id).bind(owner.into_uuid()).bind(seat.dept).bind(seat.position)
                .bind(seat.name.trim()).bind(root)
                .fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(EmployeeToolError::Conflict)?;
            sqlx::query("INSERT INTO role_training(request_id,position_id) VALUES($1,$2)")
                .bind(seat.id)
                .bind(seat.position)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            sqlx::query("INSERT INTO audit_records(actor_type,actor_human_id,action,target_type,target_id,after)
                VALUES('human',$1,'leadership.requested','hiring_request',$2,$3)")
                .bind(owner.into_uuid()).bind(seat.id)
                .bind(json!({"department":seat.dept,"position":seat.position,"candidate":seat.name.trim()}))
                .execute(&mut *tx).await.map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}
