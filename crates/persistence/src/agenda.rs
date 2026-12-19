use crate::{repository::db_error, Database};
use ai_company_application::{
    agenda::{AgendaStore, Consultation, NewPlan, PlanAction},
    employee::{EmployeeToolError as Error, Result},
    ports::{StoreError, StoreResult},
};
use ai_company_domain::{EmploymentId, HumanId};
use async_trait::async_trait;
use serde_json::Value;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;
type Tx<'a> = Transaction<'a, Postgres>;

/// Used by both the employee API and the worker checkpoint transaction.
pub(super) async fn insert(
    tx: &mut Tx<'_>,
    actor: EmploymentId,
    plan: &NewPlan,
) -> StoreResult<Option<Uuid>> {
    if !plan.valid() {
        return Ok(None);
    }
    let id:Option<Uuid>=sqlx::query_scalar(
        "INSERT INTO employee_plans(employment_id,request_id,task_id,title,due_at,wake_on,automatic)
         SELECT e.id,$2,$3,$4,$5,$6,$7 FROM employments e
         WHERE e.id=$1 AND e.status='active' AND ($3::uuid IS NULL OR EXISTS(
           SELECT FROM tasks WHERE id=$3 AND assignee=e.id AND state IN ('working','blocked')))
         ON CONFLICT(employment_id,request_id) DO UPDATE SET request_id=excluded.request_id
           WHERE employee_plans.task_id IS NOT DISTINCT FROM excluded.task_id
             AND employee_plans.title=excluded.title
             AND employee_plans.due_at IS NOT DISTINCT FROM excluded.due_at
             AND employee_plans.wake_on IS NOT DISTINCT FROM excluded.wake_on
             AND employee_plans.automatic=excluded.automatic
         RETURNING id")
         .bind(actor.into_uuid()).bind(plan.request_id).bind(plan.task_id).bind(plan.title.trim())
         .bind(plan.due_at).bind(plan.wake_on.map(|w|w.name())).bind(plan.automatic)
         .fetch_optional(&mut **tx).await.map_err(db_error)?;
    Ok(id)
}

/// Finish the public speaking turn and register separate work in one transaction.
pub(super) async fn follow_up(tx: &mut Tx<'_>, job: Uuid, speech: &str) -> StoreResult<()> {
    let id:Uuid=sqlx::query_scalar("INSERT INTO employee_plans(employment_id,request_id,title,due_at,automatic,consultation)
        SELECT employment_id,id,concat(prompt::jsonb->>'topic', E'\\n本人发言：',$2::text),now(),true,(prompt::jsonb->>'opening')::uuid
        FROM runtime_jobs WHERE id=$1 AND purpose='meeting' AND meeting_id IS NULL
        AND prompt IS JSON OBJECT AND prompt::jsonb ? 'opening' RETURNING id")
        .bind(job).bind(speech).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
    sqlx::query(
        "INSERT INTO material_shares(plan_id,material_id,ordinal)
        SELECT $1,material_id,ordinal FROM material_shares WHERE opening_job=$2",
    )
    .bind(id)
    .bind(job)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

#[async_trait]
impl AgendaStore for Database {
    async fn consult(&self, owner: HumanId, input: Consultation) -> Result<Vec<Uuid>> {
        if !input.valid() {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        crate::employee::require_owner(&mut tx, owner).await?;
        if !crate::material::can_share(&mut tx, None, &input.materials).await? {
            return Err(Error::Invalid);
        }
        let ids:Vec<Uuid>=sqlx::query_scalar("INSERT INTO employee_plans(employment_id,request_id,title,due_at,automatic,consultation,allow_sharing)
            SELECT e.id,gen_random_uuid(),$1,now(),true,$2,$3 FROM employments e
            WHERE e.id=ANY($4) AND e.status='active' ORDER BY e.id FOR SHARE OF e RETURNING id")
            .bind(input.topic.trim()).bind(input.source).bind(input.allow_sharing).bind(&input.recipients)
            .fetch_all(&mut *tx).await.map_err(db_error)?;
        if ids.len() != input.recipients.len() {
            return Err(Error::Invalid);
        }
        sqlx::query(
            "INSERT INTO material_shares(plan_id,material_id,ordinal)
             SELECT plan_id,file_id,n FROM unnest($1::uuid[]) AS p(plan_id)
             CROSS JOIN unnest($2::uuid[]) WITH ORDINALITY AS f(file_id,n)",
        )
        .bind(&ids)
        .bind(input.materials)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(ids)
    }

    async fn consultations(&self, owner: HumanId, source: Uuid) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        crate::employee::require_owner(&mut tx, owner).await?;
        let items=sqlx::query_scalar("SELECT coalesce(jsonb_agg(jsonb_build_object(
            'id',p.id,'actor',p.employment_id,'topic',p.title,'state',coalesce(p.outcome,j.state,'scheduled'),
            'response',p.response,'allow_sharing',p.allow_sharing,'materials',ARRAY(
            SELECT material_id FROM material_shares WHERE plan_id=p.id ORDER BY ordinal))
            ORDER BY p.created_at),'[]') FROM employee_plans p LEFT JOIN runtime_jobs j ON p.job_id=j.id
            WHERE p.consultation=$1").bind(source).fetch_one(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(items)
    }

    async fn close_consultations(&self, owner: HumanId, source: Uuid) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        crate::employee::require_owner(&mut tx, owner).await?;
        let origins: Vec<Uuid> = sqlx::query_scalar(
            "SELECT job_id FROM employee_plans WHERE consultation=$1
            AND job_id IS NOT NULL ORDER BY id FOR UPDATE",
        )
        .bind(source)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        sqlx::query(
            "UPDATE employee_plans SET closed_at=now(),outcome='cancelled'
            WHERE consultation=$1 AND closed_at IS NULL",
        )
        .bind(source)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        for job in origins {
            crate::dialogue::advance_origin(&mut tx, job).await?;
        }
        sqlx::query("UPDATE runtime_jobs SET state='done',steps=steps+1,updated_at=now()
            WHERE id IN (SELECT job_id FROM employee_plans WHERE consultation=$1 AND outcome='cancelled') AND state<>'done'")
            .bind(source).execute(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }

    async fn create_plan(&self, actor: EmploymentId, plan: NewPlan) -> Result<Uuid> {
        if !plan.valid() {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let id = insert(&mut tx, actor, &plan).await?;
        let Some(id) = id else {
            let duplicate:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM employee_plans WHERE employment_id=$1 AND request_id=$2)")
                .bind(actor.into_uuid()).bind(plan.request_id).fetch_one(&mut *tx).await.map_err(db_error)?;
            return Err(if duplicate {
                Error::Conflict
            } else {
                Error::Forbidden
            });
        };
        tx.commit().await.map_err(db_error)?;
        Ok(id)
    }

    async fn agenda(&self, actor: EmploymentId) -> Result<Value> {
        sqlx::query_scalar("SELECT coalesce((SELECT jsonb_agg(to_jsonb(rows) ORDER BY rows.created_at DESC) FROM (
           SELECT p.id,p.request_id,p.title,p.task_id,p.automatic,p.created_at,p.due_at,p.wake_on,p.ready_at,
             CASE WHEN p.support_origin IS NOT NULL THEN 'support' WHEN p.consultation IS NOT NULL THEN 'consultation' WHEN w.position_id IS NOT NULL THEN 'duty' WHEN w.agent_id IS NOT NULL THEN 'initiative' ELSE 'personal' END AS source,
             p.reason,p.message_id,p.closed_at,p.note,p.response,
             coalesce(p.outcome,j.state,CASE WHEN p.ready_at IS NULL THEN 'scheduled' ELSE 'due' END) AS state
           FROM employee_plans p LEFT JOIN runtime_jobs j ON j.id=p.job_id LEFT JOIN work_patterns w ON w.id=p.pattern_id
           WHERE p.employment_id=e.id ORDER BY p.closed_at NULLS FIRST,p.created_at DESC LIMIT 200
        ) rows),'[]') FROM employments e WHERE e.id=$1 AND e.status='active'")
        .bind(actor.into_uuid()).fetch_optional(self.pool()).await.map_err(db_error)?.ok_or(Error::Forbidden)
    }

    async fn act_on_plan(
        &self,
        actor: EmploymentId,
        id: Uuid,
        action: PlanAction,
        note: Option<String>,
    ) -> Result<()> {
        if note.as_ref().is_some_and(|s| s.contains('\0')) {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let row = sqlx::query(
            "SELECT p.job_id,p.closed_at IS NULL AS open,p.consultation IS NOT NULL AS consultation,
                  EXISTS(SELECT FROM project_members m WHERE m.invitation=p.id) AS invitation,
                  w.position_id IS NOT NULL AS duty,w.agent_id IS NOT NULL AS optional
           FROM employee_plans p LEFT JOIN work_patterns w ON w.id=p.pattern_id
           JOIN employments e ON e.id=p.employment_id AND e.status='active'
           WHERE p.id=$1 AND p.employment_id=$2 FOR UPDATE OF p",
        )
        .bind(id)
        .bind(actor.into_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(Error::NotFound)?;
        if !row.get::<bool, _>("open") {
            return Err(Error::Conflict);
        }
        let job: Option<Uuid> = row.get("job_id");
        match action {
            PlanAction::Retry => {
                let retried=sqlx::query("UPDATE runtime_jobs j SET state='ready',queue_position=DEFAULT,updated_at=now()
                   FROM scoped_runtime_jobs s WHERE j.id=$1 AND s.id=j.id AND j.state='failed' AND j.purpose='agenda'")
                    .bind(job).execute(&mut *tx).await.map_err(db_error)?;
                if retried.rows_affected() != 1 {
                    return Err(Error::Conflict);
                }
            }
            PlanAction::Idle | PlanAction::Cancel | PlanAction::Complete => {
                // Only an explicit project decision may close an invitation.
                if row.get::<bool, _>("invitation") {
                    return Err(Error::Forbidden);
                }
                let outcome = match action {
                    PlanAction::Complete if !row.get::<bool, _>("consultation") => "done",
                    PlanAction::Idle if row.get("optional") => "idle",
                    PlanAction::Cancel if !row.get::<bool, _>("duty") => "cancelled",
                    _ => return Err(Error::Forbidden),
                };
                sqlx::query(
                    "UPDATE employee_plans SET closed_at=now(),outcome=$2,note=$3 WHERE id=$1",
                )
                .bind(id)
                .bind(outcome)
                .bind(note)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
                if let Some(job) = job {
                    sqlx::query(
                        "UPDATE runtime_jobs SET state='done',steps=steps+1,updated_at=now()
                        WHERE id=$1 AND purpose='agenda'",
                    )
                    .bind(job)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
                    crate::dialogue::advance_origin(&mut tx, job).await?;
                }
            }
        }
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}

pub(super) async fn finish(tx: &mut Tx<'_>, job: Uuid, note: &str) -> StoreResult<()> {
    sqlx::query(
        "UPDATE employee_plans SET outcome=CASE WHEN $2::text='' THEN 'idle' ELSE 'done' END,
          note=NULLIF($2,''),closed_at=now()
          WHERE job_id=$1 AND closed_at IS NULL
            AND NOT EXISTS(SELECT FROM project_members m WHERE m.invitation=employee_plans.id)
            AND ($2<>'' OR EXISTS(
            SELECT FROM work_patterns w WHERE w.id=employee_plans.pattern_id AND w.agent_id IS NOT NULL)) RETURNING id",
    )
    .bind(job)
    .bind(note)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    Ok(())
}

impl Database {
    /// Fire once on the first eligible event. Pending reminders survive restarts.
    pub async fn advance_plans(&self) -> StoreResult<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        sqlx::query("UPDATE employee_plans p SET closed_at=now(),outcome='obsolete'
            FROM employments e WHERE p.closed_at IS NULL AND e.id=p.employment_id AND
            (e.status='ended' OR (p.task_id IS NOT NULL AND NOT EXISTS(
              SELECT FROM tasks t WHERE t.id=p.task_id AND t.assignee=e.id AND t.state IN ('working','blocked')
                AND (p.job_id IS NULL OR EXISTS(SELECT FROM runtime_jobs j WHERE j.id=p.job_id AND j.task_version=t.version)))))")
            .execute(&mut *tx).await.map_err(db_error)?;
        sqlx::query(
            "UPDATE employee_plans p SET closed_at=now(),outcome='obsolete' FROM project_members m
            WHERE m.invitation=p.id AND p.closed_at IS NULL AND (m.support_until<=now() OR EXISTS(
                SELECT FROM employments e WHERE e.id=m.employee AND e.department_id<>m.department_id))",
        )
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        crate::support::advance(&mut tx).await?;
        crate::work_profile::open_routines(&mut tx, chrono::Utc::now()).await?;
        let rows=sqlx::query("SELECT p.id,p.employment_id,p.title,p.task_id,t.version,p.automatic,msg.id message_id,
            CASE WHEN msg.id IS NOT NULL THEN 'message' WHEN change.happened THEN 'progress' ELSE 'time' END reason
            FROM employee_plans p JOIN employments e ON p.employment_id=e.id AND e.status='active'
            LEFT JOIN tasks t ON p.task_id=t.id
            LEFT JOIN LATERAL (SELECT m.id FROM employee_messages m WHERE p.wake_on='message'
                AND m.recipient_id=e.id AND m.sent_at>p.created_at AND NOT m.system_notice
                AND m.acknowledged_at IS NULL ORDER BY m.sent_at,m.id LIMIT 1) msg ON true
            LEFT JOIN LATERAL (SELECT true AS happened FROM task_events v JOIN tasks c ON c.id=v.task_id
                WHERE p.wake_on='progress' AND (c.parent_id=t.id OR c.id=t.id)
                AND v.occurred_at>p.created_at LIMIT 1) change ON true
            WHERE p.closed_at IS NULL AND p.ready_at IS NULL AND
              (p.task_id IS NULL OR (t.assignee=e.id AND t.state IN ('working','blocked')))
              AND (p.due_at<=now() OR msg.id IS NOT NULL OR change.happened)
            ORDER BY p.due_at,p.created_at LIMIT 100 FOR UPDATE OF p SKIP LOCKED")
            .fetch_all(&mut *tx).await.map_err(db_error)?;
        for row in rows {
            let reason: &str = row.get("reason");
            let job: Option<Uuid> = if row.get::<bool, _>("automatic") {
                Some(sqlx::query_scalar("INSERT INTO runtime_jobs(employment_id,purpose,prompt,task_id,task_version)
                    VALUES($1,'agenda',jsonb_build_object('plan_id',$2::uuid,'title',$3::text,'reason',$4::text)::text,$5,$6)
                    RETURNING id").bind(row.get::<Uuid,_>("employment_id")).bind(row.get::<Uuid,_>("id"))
                    .bind(row.get::<&str,_>("title")).bind(reason).bind(row.get::<Option<Uuid>,_>("task_id"))
                    .bind(row.get::<Option<i32>,_>("version")).fetch_one(&mut *tx).await.map_err(db_error)?)
            } else {
                None
            };
            sqlx::query("UPDATE employee_plans SET ready_at=now(),reason=$2,message_id=$3,job_id=$4 WHERE id=$1")
                .bind(row.get::<Uuid,_>("id")).bind(reason).bind(row.get::<Option<Uuid>,_>("message_id")).bind(job)
                .execute(&mut *tx).await.map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)
    }
}
