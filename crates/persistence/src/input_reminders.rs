//! Input handoffs are voluntary. The clock wakes the responsible person even
//! if they have no queued job, without pausing the sender or issuing grants.
use crate::{repository::db_error, Database};
use ai_company_application::{
    ports::{StoreError, StoreResult},
    runtime::Job,
};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;
const TITLE: &str = "核对任务资料交接。可按需补发、沟通，或直接结束本次提醒。";

/// Called once after the entire plan is in place, including whole assignments.
pub(crate) async fn after_plan(tx: &mut Tx<'_>, parent: Uuid, manager: Uuid) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO employee_plans(employment_id,request_id,task_id,title,due_at,automatic,input_reminder)
         SELECT t.assignee,gen_random_uuid(),t.id,$3,now(),true,true FROM tasks t
         WHERE t.id=$1 AND t.assignee=$2 AND t.autonomous
           AND EXISTS (SELECT FROM unassigned_inputs(t.id))
         ON CONFLICT DO NOTHING",
    )
    .bind(parent)
    .bind(manager)
    .bind(TITLE)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

/// Resolve the recipient from the current task relationship, never an ID or
/// address in the message. Lock parent before child, as for a late handoff.
pub(crate) async fn request(tx: &mut Tx<'_>, job: &Job, request: &str) -> StoreResult<()> {
    if request.trim().is_empty() || request.contains('\0') || request.chars().count() > 500 {
        return Err(StoreError::Constraint("invalid input request".into()));
    }
    let (parent, child): (Uuid, Uuid) = sqlx::query_as(
        "SELECT p.id,w.task_id FROM input_reminder_scope w
         JOIN tasks c ON c.id=w.task_id JOIN tasks p ON p.id=c.parent_id
         WHERE w.id=$1 AND w.employment_id=$2 AND w.steps=$3 AND w.state='waiting'
           AND w.purpose=$4 AND w.purpose IN ('plan','execute','integrate','agenda')
         FOR UPDATE OF p",
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .bind(job.steps + 1)
    .bind(&job.purpose)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    let manager: Uuid = sqlx::query_scalar(
        "SELECT h.manager FROM input_handoff_children h
         JOIN tasks c ON c.id=h.task_id JOIN employments e ON e.id=h.manager
         JOIN input_reminder_scope w ON w.task_id=h.task_id AND w.employment_id=h.employee
         WHERE h.parent_id=$1 AND h.task_id=$2 AND h.employee=$3 AND w.id=$4
         FOR UPDATE OF c FOR SHARE OF e",
    )
    .bind(parent)
    .bind(child)
    .bind(job.employment.into_uuid())
    .bind(job.id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    sqlx::query(
        "INSERT INTO employee_messages(sender_id,recipient_id,request_id,body,system_notice,input_task_id)
         SELECT $1,$2,gen_random_uuid(),$3,true,$4 WHERE NOT EXISTS (
             SELECT FROM employee_messages WHERE sender_id=$1 AND recipient_id=$2
             AND input_task_id=$4 AND acknowledged_at IS NULL AND body=$3)",
    )
    .bind(job.employment.into_uuid())
    .bind(manager)
    .bind(request.trim())
    .bind(child)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

/// Pending messages are durable events. An omission and any number of new
/// requests share one reminder, including when its model is already running.
pub(super) async fn advance(tx: &mut Tx<'_>) -> StoreResult<()> {
    sqlx::query(
        "UPDATE employee_plans p SET closed_at=now(),outcome='obsolete'
         WHERE p.input_reminder AND p.closed_at IS NULL AND p.ready_at IS NULL
           AND NOT EXISTS (SELECT FROM pending_input_requests r
                           WHERE r.parent_id=p.task_id AND r.manager=p.employment_id)
           AND NOT EXISTS (SELECT FROM unassigned_inputs(p.task_id))",
    )
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "INSERT INTO employee_plans(employment_id,request_id,task_id,title,due_at,automatic,input_reminder)
         SELECT r.manager,gen_random_uuid(),r.parent_id,$1,now(),true,true
         FROM pending_input_requests r WHERE NOT EXISTS (
           SELECT FROM employee_plans p WHERE p.task_id=r.parent_id AND p.employment_id=r.manager
             AND p.input_reminder AND p.closed_at IS NULL)
         GROUP BY r.manager,r.parent_id ON CONFLICT DO NOTHING",
    )
    .bind(TITLE)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

/// If another request arrived during inference, leave it unread. The next
/// clock tick will wake the manager once for all such arrivals.
pub(super) async fn acknowledge(tx: &mut Tx<'_>, plan: Uuid, job: Option<&Job>) -> StoreResult<()> {
    let seen = job.map(|j| {
        j.coordination
            .as_ref()
            .and_then(|c| c["handoff"]["requests"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|r| r["id"].as_str()?.parse::<Uuid>().ok())
            .collect::<Vec<_>>()
    });
    sqlx::query(
        "UPDATE employee_messages m SET acknowledged_at=clock_timestamp()
         FROM employee_plans p JOIN pending_input_requests r
           ON r.parent_id=p.task_id AND r.manager=p.employment_id
         WHERE p.id=$1 AND p.input_reminder AND m.id=r.id
           AND ($2::uuid[] IS NULL OR m.id=ANY($2))",
    )
    .bind(plan)
    .bind(seen)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

/// Resolve both when an employee sees the input and when they ask for a review.
/// The reviewer owns the parent package, not necessarily the submitted child's inputs.
pub(super) async fn accepted_inputs<'a>(
    db: impl sqlx::Executor<'a, Database = Postgres>,
    job: &Job,
) -> StoreResult<Vec<Value>> {
    if !matches!(job.purpose.as_str(), "execute" | "review" | "integrate") {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        "WITH scope AS (
            SELECT w.task_id,j.task_id AS child,t.project_id,t.project_department_id AS dept
            FROM input_reminder_scope w JOIN runtime_jobs j ON j.id=w.id
            JOIN tasks t ON t.id=w.task_id AND t.project_id IS NOT NULL
            WHERE w.id=$1 AND w.employment_id=$2 AND w.purpose=$4
              AND ((w.state='ready' AND w.steps=$3) OR (w.state='waiting' AND w.steps=$3+1))
         ), authorized AS (
            SELECT i.input_name,i.source,i.output_name,i.value
            FROM scope w JOIN resolved_inputs i ON i.target IN (w.task_id,w.child)
            JOIN tasks src ON src.id=i.source
            WHERE i.value IS NOT NULL AND (
                (i.target=w.task_id AND (i.required_at<>'integrate' OR $4='integrate'
                    OR ($4='execute' AND i.kind<>'integer')))
                OR ($4='review' AND i.target=w.child AND src.parent_id=w.task_id))
            UNION ALL
            SELECT field.key,c.id,field.key,field.value
            FROM scope w JOIN tasks c ON c.parent_id=w.task_id
            JOIN latest_submission l ON l.task_id=c.id
            CROSS JOIN LATERAL jsonb_each(l.outputs) field
            WHERE $4='integrate' AND c.state='completed'
         )
         SELECT jsonb_build_object('input',i.input_name,'source',src.id,'submission',s.version,
            'output',i.output_name,'department',d.name,'employee',m.employee,
            'value',CASE WHEN jsonb_typeof(i.value)='string' AND length(i.value#>>'{}')>1000
                         THEN to_jsonb(left(i.value#>>'{}',1000)||'…') ELSE i.value END)
         FROM authorized i JOIN tasks src ON src.id=i.source AND src.state='completed'
         JOIN scope w ON w.project_id=src.project_id AND w.dept<>src.project_department_id
         JOIN latest_submission s ON s.task_id=src.id
         JOIN departments d ON d.id=src.project_department_id
         LEFT JOIN active_project_members m ON m.project_id=src.project_id AND m.employee=src.assignee
           AND m.department_id=d.id AND m.support_until IS NULL
         WHERE jsonb_typeof(i.value) IN ('number','string')
         ORDER BY src.id,i.output_name,i.input_name",
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .bind(job.steps)
    .bind(&job.purpose)
    .fetch_all(db)
    .await
    .map_err(db_error)
}

pub(crate) async fn context(db: &Database, job: &Job) -> StoreResult<Option<Value>> {
    if job.coordination.is_none()
        || !matches!(
            job.purpose.as_str(),
            "plan" | "execute" | "integrate" | "agenda" | "review" | "unblock"
        )
    {
        return Ok(None);
    }
    sqlx::query_scalar(
        "WITH scope AS (
             SELECT * FROM input_reminder_scope
             WHERE id=$1 AND employment_id=$2 AND steps=$3 AND purpose=$4 AND state='ready'
         ), inputs AS (
             SELECT i.target,i.input_name AS name,i.kind,i.required_at,i.value IS NOT NULL AS ready
             FROM scope s JOIN effective_inputs i ON i.target=s.task_id
         )
         SELECT jsonb_build_object(
            'reminder',s.reminder,
            'can_request',s.purpose IN ('plan','execute','integrate','agenda') AND EXISTS(
                SELECT FROM input_handoff_children h
                WHERE h.task_id=s.task_id AND h.employee=s.employment_id),
            'inputs',ARRAY(SELECT to_jsonb(i)-'target' FROM inputs i ORDER BY i.name),
            'unassigned',ARRAY(SELECT name FROM unassigned_inputs(s.task_id) name
                               WHERE s.reminder ORDER BY name),
            'children',ARRAY(
                SELECT jsonb_build_object('task_id',h.task_id,'employee',h.employee,
                       'objective',left(h.objective,120),'state',h.state,
                       'inputs',ARRAY(SELECT f.input_name FROM effective_inputs f
                                      WHERE f.target=h.task_id ORDER BY f.input_name))
                FROM input_handoff_children h WHERE h.parent_id=s.task_id AND h.manager=s.employment_id
                  AND EXISTS(SELECT FROM inputs)
                ORDER BY h.task_id),
            'requests',ARRAY(
                SELECT jsonb_build_object('id',r.id,'task_id',r.task_id,'employee',r.employee,'request',r.body)
                FROM pending_input_requests r WHERE r.parent_id=s.task_id AND r.manager=s.employment_id AND s.reminder
                ORDER BY r.sent_at,r.id LIMIT 12)
         ) FROM scope s",
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .bind(job.steps)
    .bind(&job.purpose)
    .fetch_optional(db.pool())
    .await
    .map_err(db_error)
}
