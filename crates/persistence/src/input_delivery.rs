//! Forwarded inputs may arrive after work has started. Keep them out of the
//! persisted assignment and resolve just the selected versions at dispatch.
use crate::repository::db_error;
use ai_company_application::{
    ports::{StoreError, StoreResult},
    runtime::Job,
};
use serde_json::{json, Value};
use sqlx::{Executor, Postgres, Transaction};
use uuid::Uuid;

pub(super) async fn fixed_inputs(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    phase: &str,
) -> StoreResult<Option<Value>> {
    sqlx::query_scalar(
        "SELECT CASE WHEN count(*)=count(value) THEN coalesce(jsonb_object_agg(input_name,value),'{}') END
         FROM input_values WHERE target=$1 AND NOT forwarded AND (required_at='execute' OR $2='integrate')",
    )
    .bind(task)
    .bind(phase)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)
}

pub(super) fn attach(
    job: &mut Job,
    versions: Option<Value>,
    contents: Option<Value>,
    draft: Option<String>,
) -> StoreResult<()> {
    if let Some(draft) = draft {
        job.progress
            .push_str("\n上次暂存的草稿，核对实际资料后可自行沿用、调整或重做。\n");
        job.progress.push_str(&draft);
    }
    let Some(versions) = versions else {
        return Ok(());
    };
    let data = job.coordination.as_mut().ok_or(StoreError::StaleVersion)?;
    data["handoff"]["versions"] = versions;
    let Some(contents) = contents else {
        return Ok(());
    };
    let mut prompt: Value =
        serde_json::from_str(&job.prompt).map_err(|_| StoreError::StaleVersion)?;
    let key = if job.purpose == "execute" {
        if let Some(Value::String(text)) = prompt.get_mut("work_prompt") {
            text.push_str(&format!("\n\n负责人转交的已验收输入：{contents}"));
        }
        "resolved_inputs"
    } else {
        "inputs"
    };
    let inputs = prompt
        .as_object_mut()
        .ok_or(StoreError::StaleVersion)?
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or(StoreError::StaleVersion)?;
    inputs.extend(
        contents
            .as_object()
            .ok_or(StoreError::StaleVersion)?
            .clone(),
    );
    job.prompt = prompt.to_string();
    Ok(())
}

/// The scheduler must never turn a provisional result into a submission just
/// because the missing file was approved. Wake only this specific kind of wait.
pub(super) async fn reconcile<'a>(
    db: impl Executor<'a, Database = Postgres>,
    job: Option<Uuid>,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE runtime_jobs j SET
             state=CASE WHEN h.pending_delivery THEN 'waiting' ELSE 'ready' END,
             handoff_draft=CASE WHEN j.state='done' THEN j.progress ELSE j.handoff_draft END,
             handoff_waiting=h.pending_delivery,
             progress=CASE WHEN h.pending_delivery THEN '已暂存草稿，等待负责人转交的必要资料。'
                      ELSE '转交资料已到达或版本发生变化。请核对实际内容后再提交。' END,
             updated_at=now(),queue_position=DEFAULT
         FROM live_handoffs h, tasks t
         WHERE ($1::uuid IS NULL OR j.id=$1) AND j.task_id=h.target AND t.id=j.task_id
           AND t.version=j.task_version AND t.assignee=j.employment_id AND t.state='working'
           AND j.purpose IN ('execute','integrate') AND j.owner_request IS NULL
           AND ((j.state='waiting' AND j.handoff_waiting AND NOT h.pending_delivery)
             OR (j.state='done' AND h.required_versions IS NOT NULL
               AND CASE WHEN j.progress IS JSON OBJECT THEN j.progress::jsonb ? 'outputs' ELSE false END
               AND (h.pending_delivery OR NOT coalesce(j.handoff_versions,'{}') @> h.required_versions)))",
    )
    .bind(job)
    .execute(db)
    .await
    .map_err(db_error)?;
    Ok(())
}
