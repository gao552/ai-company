//! Limits are for the single automatic dispatcher, never the human work API.
use crate::{
    material::principal,
    project::{audit, lock_project},
    repository::db_error,
    Database,
};
use ai_company_application::{
    employee::{EmployeeToolError as Error, Result},
    ports::StoreResult,
    project::Operation,
    runtime::Job,
};
use ai_company_domain::{task::Participant, HumanId};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

pub(super) type Occupied = Arc<Mutex<Vec<Uuid>>>;
pub struct Permit(Option<(Occupied, Uuid)>);

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some((slots, id)) = &self.0 {
            let mut slots = slots.lock().unwrap();
            if let Some(index) = slots.iter().position(|v| v == id) {
                slots.swap_remove(index);
            }
        }
    }
}

impl Database {
    pub(super) fn occupied(&self) -> Vec<Uuid> {
        self.occupied.lock().unwrap().clone()
    }

    /// A cancellation or a service restart releases a slot without a persisted lease.
    pub async fn automation_permit(&self, job: &Job) -> StoreResult<Option<Permit>> {
        let Some((id,limit))=sqlx::query_as::<_,(Option<Uuid>,Option<i32>)>(
            "SELECT x.project_id,u.slots FROM ready_runtime_jobs j JOIN job_projects x ON x.id=j.id
             LEFT JOIN project_usage u ON u.project_id=x.project_id
             WHERE j.id=$1 AND j.steps=$2 AND j.employment_id=$3 AND (x.project_id IS NULL OR u.enabled)")
            .bind(job.id).bind(job.steps).bind(job.employment.into_uuid())
            .fetch_optional(self.pool()).await.map_err(db_error)? else {return Ok(None)};
        let Some(id) = id else {
            return Ok(Some(Permit(None)));
        };
        let mut slots = self.occupied.lock().unwrap();
        if limit.is_some_and(|n| slots.iter().filter(|v| **v == id).count() >= n as usize) {
            return Ok(None);
        }
        slots.push(id);
        Ok(Some(Permit(Some((self.occupied.clone(), id)))))
    }
}

pub(super) async fn apply(
    db: &Database,
    owner: HumanId,
    id: Uuid,
    command: Option<Operation>,
) -> Result<Value> {
    let actor = Participant::Human(owner);
    let mut tx = db.pool().begin().await.map_err(db_error)?;
    principal(&mut tx, actor).await?;
    if let Some(op) = command {
        lock_project(&mut tx, id).await?;
        let event = match op {
            Operation::PublishPolicy {
                expected,
                ref notice,
                ref approvals,
            } => {
                if expected < 0 || !ai_company_application::project::valid_policy(notice, approvals)
                {
                    return Err(Error::Invalid);
                }
                // lock_project serializes first publication too. Replaying a stale
                // edit or the same policy cannot produce another wake-up.
                sqlx::query(
                    "INSERT INTO project_policies(project_id,revision,notice,approvals)
                    SELECT p.id,$2::int+1,$3,$4 FROM projects p
                    LEFT JOIN project_policies old ON old.project_id=p.id
                    WHERE p.id=$1 AND p.owner_id=$5 AND coalesce(old.revision,0)=$2
                      AND (old.notice,old.approvals) IS DISTINCT FROM ($3,$4)
                    ON CONFLICT(project_id) DO UPDATE SET revision=excluded.revision,
                    notice=excluded.notice,approvals=excluded.approvals,published_at=now()
                    RETURNING project_id",
                )
                .bind(id)
                .bind(expected)
                .bind(notice.trim())
                .bind(json!(approvals))
                .bind(owner.into_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .ok_or(Error::Conflict)?;
                "project.policy_published"
            }
            Operation::Configure {
                expected,
                paused,
                slots,
                token_limit,
                idle_minutes,
            } => {
                if expected < 0
                    || slots.is_some_and(|n| !(1..=1024).contains(&n))
                    || token_limit.is_some_and(|n| n < 1)
                    || idle_minutes < 1
                {
                    return Err(Error::Invalid);
                }
                sqlx::query("INSERT INTO project_automation(project_id,revision,paused,slots,token_limit,idle_minutes)
                    SELECT project_id,revision+1,$3,$4,$5,$6 FROM project_usage WHERE project_id=$1 AND revision=$2
                    ON CONFLICT(project_id) DO UPDATE SET revision=excluded.revision,paused=excluded.paused,
                      slots=excluded.slots,token_limit=excluded.token_limit,idle_minutes=excluded.idle_minutes
                    RETURNING project_id")
                    .bind(id).bind(expected).bind(paused).bind(slots).bind(token_limit).bind(idle_minutes)
                    .fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
                "automation.configure"
            }
            Operation::Retry { job, step } => {
                // A failed turn keeps its seat and may resume only while still in scope.
                sqlx::query("UPDATE runtime_jobs j SET state='ready',updated_at=clock_timestamp(),queue_position=DEFAULT
                    FROM job_projects x JOIN restartable_jobs s ON s.id=x.id
                    WHERE x.project_id=$1 AND x.id=$2 AND j.id=x.id AND j.steps=$3
                    AND j.state IN ('failed','waiting') AND j.owner_request IS NULL AND j.recovery_attempt IS NULL
                    RETURNING j.id")
                    .bind(id).bind(job).bind(step).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
                "automation.retry"
            }
            Operation::ConfirmRecovery {
                job,
                step,
                attempt,
                ref note,
            } => {
                if note.trim().is_empty() || note.chars().count() > 1000 {
                    return Err(Error::Invalid);
                }
                sqlx::query(
                    "UPDATE runtime_jobs j SET state='ready',updated_at=clock_timestamp(),queue_position=DEFAULT,
                       recovery_attempt=NULL,recovery_note=concat_ws(chr(10),j.recovery_note,$5::text)
                     FROM job_projects x JOIN restartable_jobs s ON s.id=x.id
                     WHERE x.project_id=$1 AND x.id=$2 AND j.id=x.id AND j.steps=$3
                     AND j.state='failed' AND j.recovery_attempt=$4 RETURNING j.id",
                )
                .bind(id)
                .bind(job)
                .bind(step)
                .bind(attempt)
                .bind(note.trim())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .ok_or(Error::Conflict)?;
                "automation.confirm_recovery"
            }
        };
        audit(&mut tx, actor, id, event, json!(op)).await?;
    }
    // Only operational metadata, never private prompts, tool sessions or drafts.
    let query = format!("WITH work AS (
        SELECT j.id,j.employment_id,j.task_id,j.purpose,j.steps,j.state,j.updated_at,j.failures,
            j.owner_request IS NOT NULL AS assistance,
            CASE WHEN j.state='failed' THEN (SELECT retry_at FROM ({}) recovery
                WHERE recovery.id=j.id AND recovery.steps=j.steps) END AS retry_at,
            j.recovery_attempt IS NULL AND EXISTS(SELECT FROM restartable_jobs r WHERE r.id=j.id) AS restartable,
            (SELECT jsonb_build_object('attempt',a.id,'step',a.step,'outcome',a.outcome,
                'tools',(SELECT jsonb_agg(to_jsonb(c)-'attempt_id' ORDER BY c.started_at,c.id)
                      FROM work_tool_calls c WHERE c.attempt_id=a.id))
             FROM work_attempts a WHERE a.id=j.recovery_attempt) AS recovery
            FROM job_projects x
            JOIN runtime_jobs j ON j.id=x.id JOIN scoped_runtime_jobs s ON s.id=j.id
            WHERE x.project_id=$1 AND j.state<>'done'
    ), repeats AS (
        SELECT t.id AS task,t.assignee AS employee,e.action,count(*) AS count
        FROM task_events e JOIN tasks t ON t.id=e.task_id
        WHERE t.project_id=$1 AND e.action IN ('return','block','iterate')
         AND t.state NOT IN ('completed','declined')
        GROUP BY t.id,t.assignee,e.action HAVING count(*)>=2
    )
    SELECT to_jsonb(u) || jsonb_build_object(
        'policy',(SELECT to_jsonb(pol)-'project_id' FROM project_policies pol WHERE pol.project_id=u.project_id),
        'no_progress',u.enabled AND EXISTS(SELECT FROM work w WHERE w.state='ready')
           AND now()-greatest(p.created_at,
              (SELECT max(e.occurred_at) FROM task_events e JOIN tasks t ON t.id=e.task_id WHERE t.project_id=p.id),
              (SELECT max(CASE WHEN j.state='done' THEN j.updated_at ELSE j.enqueued_at END)
                 FROM job_projects x JOIN runtime_jobs j ON j.id=x.id WHERE x.project_id=p.id))
              >=u.idle_minutes*interval '1 minute',
        'jobs',coalesce((SELECT jsonb_agg(to_jsonb(w)||jsonb_build_object(
            'stalled',u.enabled AND now()-w.updated_at >= u.idle_minutes*interval '1 minute'
              AND w.state='ready' AND EXISTS(SELECT FROM ready_runtime_jobs a WHERE a.id=w.id))
            ORDER BY w.id) FROM work w),'[]'),
        'waits',coalesce((SELECT jsonb_agg(to_jsonb(w)-'project_id' ORDER BY w.task,w.kind,w.employee,w.awaiting,w.source)
            FROM project_waits w WHERE w.project_id=u.project_id),'[]'),
        'repeats',coalesce((SELECT jsonb_agg(r ORDER BY r.task,r.action) FROM repeats r),'[]'),
        'stalled_tasks',coalesce((SELECT jsonb_agg(t.id ORDER BY t.id) FROM tasks t
          JOIN task_events e ON e.task_id=t.id AND e.version=t.version
          WHERE t.project_id=u.project_id AND t.state IN ('working','proposed')
          AND u.enabled AND now()-greatest(e.occurred_at,coalesce((SELECT max(updated_at)
            FROM runtime_jobs WHERE task_id=t.id AND task_version=t.version),e.occurred_at))>=u.idle_minutes*interval '1 minute'
          AND NOT EXISTS(SELECT FROM project_waits w WHERE w.task=t.id)
          AND NOT EXISTS(SELECT FROM work w WHERE w.task_id=t.id)
          AND NOT EXISTS(SELECT FROM hiring_requests h WHERE h.related_task_id=t.id AND h.status='pending')),'[]'))
        FROM project_usage u JOIN projects p ON p.id=u.project_id WHERE p.id=$1 AND p.owner_id=$2",
        crate::autonomous::AUTO_RECOVERY);
    // Expanding the nested job and wait views makes join-order search cost
    // more than the read itself. Reuse a plan (never results) on each pooled
    // connection, without changing the planner for subsequent transactions.
    sqlx::query(
        "SELECT set_config('join_collapse_limit','1',true),
                set_config('from_collapse_limit','1',true),
                set_config('plan_cache_mode','force_generic_plan',true)",
    )
    .execute(&mut *tx)
    .await
    .map_err(db_error)?;
    let result = sqlx::query_scalar(&query)
        .bind(id)
        .bind(owner.into_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(Error::NotFound)?;
    tx.commit().await.map_err(db_error)?;
    Ok(result)
}
