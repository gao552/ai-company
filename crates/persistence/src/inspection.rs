//! A stage preview is independent of the formal delivery and its decision.
//! Only the named outputs are frozen. No session, draft log or private notes
//! are ever read by the manager.
use crate::{repository::db_error, Database};
use ai_company_application::{
    action::Coordination,
    delivery::{is_valid_output_value, Outputs},
    ports::{StoreError, StoreResult},
    runtime::Job,
    task::TaskError,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

fn invalid() -> StoreError {
    StoreError::Constraint("invalid work inspection".into())
}

/// A current assignment, not a remembered contact or a preview identifier,
/// authorizes an inspection. Serialize a preview with any concurrent change
/// of responsibility by locking parent before child.
async fn parties(
    tx: &mut Tx<'_>,
    task: Uuid,
    manager: Option<Uuid>,
    employee: Option<Uuid>,
    scope: Option<Uuid>,
) -> StoreResult<(Uuid, Uuid, Uuid, i32)> {
    let parent: Uuid = sqlx::query_scalar(
        "SELECT p.id FROM tasks c JOIN tasks p ON p.id=c.parent_id WHERE c.id=$1
         AND ($2::uuid IS NULL OR p.id=$2) AND ($3::uuid IS NULL OR p.assignee=$3)
         AND ($4::uuid IS NULL OR c.assignee=$4) FOR UPDATE OF p",
    )
    .bind(task)
    .bind(scope)
    .bind(manager)
    .bind(employee)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    sqlx::query_as(
        "SELECT h.parent_id,h.manager,h.employee,c.version FROM input_handoff_parties h
         JOIN tasks c ON c.id=h.task_id AND c.assignee=h.employee
         JOIN employments m ON m.id=h.manager AND m.status='active'
         JOIN employments e ON e.id=h.employee AND e.status='active'
         WHERE h.task_id=$1 AND h.parent_id=$2
           AND ($3::uuid IS NULL OR h.manager=$3) AND ($4::uuid IS NULL OR h.employee=$4)
         FOR UPDATE OF c FOR SHARE OF m,e",
    )
    .bind(task)
    .bind(parent)
    .bind(manager)
    .bind(employee)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)
}

/// Return the inspection ID. A missing preview records a request instead of
/// inspecting private files or waiting on the employee.
pub(crate) async fn inspect(
    tx: &mut Tx<'_>,
    manager: Uuid,
    scope: Option<Uuid>,
    task: Uuid,
    snapshot: Option<Uuid>,
) -> StoreResult<Option<Uuid>> {
    let (_, _, employee, revision) = parties(tx, task, Some(manager), None, scope).await?;
    let selected: Option<(Uuid, i32)> = sqlx::query_as(
        "SELECT id,task_version FROM work_snapshots
         WHERE task_id=$1 AND manager=$2 AND employee=$3
           AND CASE WHEN $4::uuid IS NULL THEN task_version=$5 ELSE id=$4 END
         ORDER BY version DESC LIMIT 1",
    )
    .bind(task)
    .bind(manager)
    .bind(employee)
    .bind(snapshot)
    .bind(revision)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?;
    if let Some((id, version)) = selected {
        let inspection = sqlx::query_scalar(
            "INSERT INTO work_inspections(task_id,manager,employee,task_version,snapshot)
             VALUES($1,$2,$3,$4,$5) RETURNING id",
        )
        .bind(task)
        .bind(manager)
        .bind(employee)
        .bind(version)
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        return Ok(Some(inspection));
    }
    if snapshot.is_some() {
        return Err(StoreError::StaleVersion);
    }
    sqlx::query(
        "INSERT INTO work_inspections(task_id,manager,employee,task_version)
         SELECT $1,$2,$3,$4 WHERE EXISTS(
             SELECT FROM input_handoff_children WHERE task_id=$1 AND manager=$2 AND employee=$3)
         ON CONFLICT (task_id,manager,employee) WHERE snapshot IS NULL
             DO UPDATE SET task_version=excluded.task_version RETURNING id",
    )
    .bind(task)
    .bind(manager)
    .bind(employee)
    .bind(revision)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    Ok(None)
}

pub(crate) async fn feedback(
    tx: &mut Tx<'_>,
    manager: Uuid,
    inspection: Uuid,
    feedback: &str,
) -> StoreResult<()> {
    let text = feedback.trim();
    if text.is_empty() || text.contains('\0') || text.chars().count() > 2000 {
        return Err(invalid());
    }
    let (task, employee, version): (Uuid, Uuid, i32) = sqlx::query_as(
        "SELECT i.task_id,i.employee,s.version FROM work_inspections i
         JOIN work_snapshots s ON s.id=i.snapshot
         WHERE i.id=$1 AND i.manager=$2 AND i.feedback_at IS NULL",
    )
    .bind(inspection)
    .bind(manager)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    parties(tx, task, Some(manager), Some(employee), None).await?;
    sqlx::query(
        "UPDATE work_inspections SET feedback=$2,feedback_at=clock_timestamp()
         WHERE id=$1 AND feedback_at IS NULL RETURNING id",
    )
    .bind(inspection)
    .bind(text)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    sqlx::query(
        "INSERT INTO employee_messages(sender_id,recipient_id,request_id,system_notice,body)
         VALUES($1,$2,$3,true,$4)",
    )
    .bind(manager)
    .bind(employee)
    .bind(inspection)
    .bind(format!(
        "任务 {task} 的阶段检查意见（第 {version} 版，仅供参考）\n{text}"
    ))
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

enum Publication<'a> {
    Checkpoint,
    Shown,
    Requested(Option<&'a str>),
}

async fn publish(
    db: &Database,
    tx: &mut Tx<'_>,
    job: &Job,
    outputs: &Outputs,
    publication: Publication<'_>,
) -> StoreResult<Option<i32>> {
    let passive = matches!(publication, Publication::Checkpoint);
    let requested = matches!(publication, Publication::Requested(_));
    let question = match publication {
        Publication::Requested(q) => q.map(str::trim).filter(|s| !s.is_empty()),
        _ => None,
    };
    if outputs.is_empty()
        || !outputs.values().all(is_valid_output_value)
        || question.is_some_and(|s| s.chars().count() > 500 || s.contains('\0'))
    {
        return Err(invalid());
    }
    let actor = job.employment.into_uuid();
    let task: Uuid = sqlx::query_scalar(
        "SELECT task_id FROM inspection_jobs WHERE id=$1 AND employment_id=$2
         AND steps=$3 AND purpose=$4 AND purpose IN ('execute','integrate') AND state=$5",
    )
    .bind(job.id)
    .bind(actor)
    .bind(job.steps + 1)
    .bind(&job.purpose)
    .bind(if passive { "ready" } else { "waiting" })
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    let (parent, manager, _, revision) = parties(tx, task, None, Some(actor), None).await?;
    let brief = crate::task::load_brief(tx, task)
        .await?
        .ok_or_else(invalid)?;
    if outputs.keys().any(|key| !brief.outputs.contains(key)) {
        return Err(invalid());
    }
    let frozen = db
        .freeze_outputs(tx, task, outputs)
        .await
        .map_err(|error| match error {
            TaskError::Store(err) => err,
            _ => invalid(),
        })?;
    let mut payload = json!(outputs);
    for (name, value) in frozen.as_object().ok_or_else(invalid)? {
        payload[name] = value.clone();
    }
    let hash = hex::encode(Sha256::digest(
        serde_json::to_vec(&payload).map_err(|_| invalid())?,
    ));
    // A background checkpoint with unchanged files must not replace an
    // employee's newer, deliberately selected preview.
    if passive {
        let same: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM (
               (SELECT sha256 FROM work_snapshots WHERE task_id=$1 AND manager=$2 AND employee=$3
                 AND task_version=$5 AND passive ORDER BY version DESC LIMIT 1)
               UNION ALL
               (SELECT sha256 FROM work_snapshots WHERE task_id=$1 AND manager=$2 AND employee=$3
                 AND task_version=$5 ORDER BY version DESC LIMIT 1)
             ) recent WHERE sha256=$4)",
        )
        .bind(task)
        .bind(manager)
        .bind(actor)
        .bind(&hash)
        .bind(revision)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if same {
            return Ok(None);
        }
    }
    let (snapshot,version):(Uuid,i32)=sqlx::query_as(
        "INSERT INTO work_snapshots(task_id,task_version,version,manager,employee,objective,criteria,
                                    outputs,sha256,passive,requested,question)
         SELECT t.id,t.version,coalesce((SELECT max(s.version) FROM work_snapshots s WHERE s.task_id=t.id),0)+1,
                $2,$3,t.objective,t.criteria,$4,$5,$6,$7,$8
         FROM tasks t JOIN scoped_runtime_jobs j ON j.task_id=t.id
         WHERE t.id=$1 AND j.id=$9 AND j.employment_id=$3 AND t.state='working' RETURNING id,version",
    )
    .bind(task).bind(manager).bind(actor).bind(&payload).bind(hash)
    .bind(passive).bind(requested).bind(question).bind(job.id)
    .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
    let pending = sqlx::query(
        "UPDATE work_inspections SET snapshot=$4,task_version=$5,scheduled=true
         WHERE task_id=$1 AND manager=$2 AND employee=$3 AND snapshot IS NULL",
    )
    .bind(task)
    .bind(manager)
    .bind(actor)
    .bind(snapshot)
    .bind(revision)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?
    .rows_affected()
        > 0;
    if requested && !pending {
        sqlx::query(
            "INSERT INTO work_inspections(task_id,task_version,manager,employee,snapshot,scheduled)
             VALUES($1,$2,$3,$4,$5,true)",
        )
        .bind(task)
        .bind(revision)
        .bind(manager)
        .bind(actor)
        .bind(snapshot)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    }
    if requested || pending {
        sqlx::query(
            "INSERT INTO employee_plans(employment_id,request_id,task_id,title,due_at,automatic,inspection_snapshot)
             VALUES($1,gen_random_uuid(),$2,'查看阶段成果。可反馈或直接结束，不影响员工继续工作。',now(),true,$3)",
        )
        .bind(manager).bind(parent).bind(snapshot)
        .execute(&mut **tx).await.map_err(db_error)?;
    }
    Ok(Some(version))
}

pub(crate) async fn checkpoint(
    db: &Database,
    tx: &mut Tx<'_>,
    job: &Job,
    outputs: &Outputs,
) -> StoreResult<()> {
    publish(db, tx, job, outputs, Publication::Checkpoint)
        .await
        .map(|_| ())
}

pub(crate) async fn act(
    db: &Database,
    tx: &mut Tx<'_>,
    job: &Job,
    command: &Coordination,
) -> StoreResult<String> {
    let manager = job.employment.into_uuid();
    match command {
        Coordination::ShowProgress { outputs, .. }
        | Coordination::RequestInspection { outputs, .. } => {
            let kind = match command {
                Coordination::RequestInspection { question, .. } => {
                    Publication::Requested(question.as_deref())
                }
                _ => Publication::Shown,
            };
            let version = publish(db, tx, job, outputs, kind)
                .await?
                .ok_or_else(invalid)?;
            let receipt = if matches!(command, Coordination::RequestInspection { .. }) {
                "已通知直属负责人检查"
            } else {
                "已展示"
            };
            Ok(format!(
                "第 {version} 版阶段成果{receipt}。可直接继续工作。"
            ))
        }
        Coordination::ListInspections { offset, .. } => {
            sqlx::query("UPDATE runtime_jobs r SET inspection_offset=$4 FROM inspection_jobs j
                WHERE r.id=j.id AND j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='waiting'
                RETURNING r.id")
                .bind(job.id).bind(manager).bind(job.steps+1).bind(i64::from(*offset))
                .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
            Ok("可检查任务见 inspection.children。".into())
        }
        Coordination::InspectWork {
            task_id, snapshot, ..
        } => {
            let scope: Option<Uuid> = sqlx::query_scalar(
                "SELECT task_id FROM inspection_jobs WHERE id=$1 AND employment_id=$2
                 AND steps=$3 AND state='waiting' AND purpose=$4",
            )
            .bind(job.id)
            .bind(manager)
            .bind(job.steps + 1)
            .bind(&job.purpose)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::StaleVersion)?;
            let selected = inspect(tx, manager, scope, *task_id, *snapshot).await?;
            sqlx::query("UPDATE runtime_jobs SET inspection_id=$2 WHERE id=$1")
                .bind(job.id)
                .bind(selected)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            Ok(if selected.is_some() {
                "已打开阶段成果，见 inspection.current。"
            } else {
                "当前尚无展示版本。已请员工在方便时展示，可继续其他工作。"
            }
            .into())
        }
        Coordination::InspectionFeedback {
            snapshot,
            feedback: text,
            ..
        } => {
            let inspection = sqlx::query_scalar(
                "SELECT i.id FROM inspection_jobs j JOIN work_inspections i ON i.id=j.selection
                 WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.purpose=$4
                   AND j.state='waiting' AND i.snapshot=$5 AND i.manager=$2",
            )
            .bind(job.id)
            .bind(manager)
            .bind(job.steps + 1)
            .bind(&job.purpose)
            .bind(snapshot)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::StaleVersion)?;
            feedback(tx, manager, inspection, text).await?;
            Ok("已把本版检查意见送达员工。任务要求和验收状态保持不变。".into())
        }
        _ => Err(invalid()),
    }
}

/// The manager gets a bounded index. Only explicitly opened or requested
/// snapshots include their contents. A new preview cannot change that choice.
pub(crate) async fn context(db: &Database, job: &Job) -> StoreResult<Option<Value>> {
    if job.coordination.is_none()
        || !matches!(
            job.purpose.as_str(),
            "execute" | "integrate" | "plan" | "agenda" | "review" | "unblock"
        )
    {
        return Ok(None);
    }
    let result=sqlx::query_scalar::<_,Value>(
        "WITH scope AS (
            SELECT * FROM inspection_jobs
            WHERE id=$1 AND employment_id=$2 AND steps=$3 AND purpose=$4 AND state='ready'
         ), own AS (
            SELECT h.* FROM input_handoff_children h JOIN scope j
              ON h.task_id=j.task_id AND h.employee=j.employment_id
            WHERE h.state IN ('working','blocked')
         )
         SELECT jsonb_build_object(
            'offset',j.inspection_offset,
            'reminder',j.reminder,
            'can_share',j.purpose IN ('execute','integrate') AND EXISTS(SELECT FROM own WHERE state='working'),
            'requested',EXISTS(SELECT FROM own h JOIN work_inspections i
                 ON i.task_id=h.task_id AND i.manager=h.manager AND i.employee=h.employee
                 WHERE i.snapshot IS NULL),
            'children',ARRAY(
                SELECT jsonb_build_object('task_id',h.task_id,'employee',h.employee,
                     'objective',left(h.objective,120),'latest',s.id,'version',s.version)
                FROM input_handoff_children h JOIN tasks t ON t.id=h.task_id
                LEFT JOIN LATERAL (
                    SELECT a.id,a.version FROM work_snapshots a
                    WHERE a.task_id=h.task_id AND a.manager=h.manager AND a.employee=h.employee
                      AND a.task_version=t.version ORDER BY a.version DESC LIMIT 1
                ) s ON true
                WHERE h.manager=j.employment_id AND h.state IN ('working','blocked')
                  AND (j.task_id IS NULL OR h.parent_id=j.task_id)
                ORDER BY h.task_id LIMIT 13 OFFSET j.inspection_offset),
            'current',(
                SELECT (to_jsonb(s)-'manager'-'passive'-'sha256') || jsonb_build_object('snapshot',s.id,'inspection',i.id)
                FROM work_inspections i JOIN visible_work_snapshots s ON s.id=i.snapshot
                WHERE i.id=j.selection AND i.manager=j.employment_id AND i.feedback IS NULL
                  AND (j.task_id IS NULL OR s.parent_id=j.task_id)),
            'feedback',ARRAY(
                SELECT jsonb_build_object('snapshot',i.snapshot,'version',s.version,
                    'task_version',s.task_version,'manager',i.manager,
                    'feedback',i.feedback,'at',i.feedback_at)
                FROM own h JOIN work_inspections i
                  ON i.task_id=h.task_id AND i.manager=h.manager AND i.employee=h.employee
                JOIN work_snapshots s ON s.id=i.snapshot
                WHERE i.feedback IS NOT NULL ORDER BY i.feedback_at DESC LIMIT 3)
         ) FROM scope j",
    )
    .bind(job.id).bind(job.employment.into_uuid()).bind(job.steps).bind(&job.purpose)
    .fetch_optional(db.pool()).await.map_err(db_error)?;
    Ok(result
        .map(|mut v| {
            if let Some(children) = v["children"].as_array_mut() {
                let more = children.len() > 12;
                children.truncate(12);
                v["has_more"] = json!(more);
            }
            v
        })
        .filter(|v| {
            v["reminder"] == true
                || v["offset"].as_u64().unwrap_or_default() > 0
                || v["can_share"] == true
                || v["requested"] == true
                || v["current"].is_object()
                || ["children", "feedback"]
                    .iter()
                    .any(|k| v[*k].as_array().is_some_and(|a| !a.is_empty()))
        }))
}
