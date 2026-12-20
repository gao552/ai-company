//! A preparation is a private agenda item. Only the employee decides what to
//! repeat in a subsequent public speech. No tool or write access is granted.
use crate::repository::db_error;
use ai_company_application::{
    action::Preparation,
    ports::{StoreError, StoreResult},
    runtime::{Job, Outcome, Step},
};
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;
type Tx<'a> = Transaction<'a, Postgres>;

// Every lookup below starts with the plan locked by checkpoint_session.
pub(super) async fn record(tx: &mut Tx<'_>, plan: Uuid, job: &Job, step: &Step) -> StoreResult<()> {
    let actor = job.employment.into_uuid();
    let mut state = "ready";
    let mut delay = None;
    let mut reading: Option<Value> = None;
    let mut revisit = None;
    let note = match step.outcome {
        Outcome::Failed => return Ok(()), // the saved personal note survives a failed turn
        Outcome::Done => {
            state = "done";
            step.progress.clone()
        }
        // The server's public reader returns the observation, not a command
        // supplied by another employee or by the project owner.
        Outcome::Continue => {
            let result: Value =
                serde_json::from_str(&step.progress).map_err(|_| StoreError::StaleVersion)?;
            let web: bool =
                sqlx::query_scalar("SELECT research_web FROM employee_plans WHERE id=$1")
                    .bind(plan)
                    .fetch_one(&mut **tx)
                    .await
                    .map_err(db_error)?;
            if !web || !result["reading"].is_object() {
                return Err(StoreError::StaleVersion);
            }
            reading = Some(result["reading"].clone());
            result["progress"]
                .as_str()
                .ok_or(StoreError::StaleVersion)?
                .to_owned()
        }
        Outcome::Coordinate => {
            let cmd = Preparation::parse(&step.progress).ok_or(StoreError::StaleVersion)?;
            let note = cmd.note().to_owned();
            match cmd {
                Preparation::Continue { .. } => {}
                Preparation::Pause { .. } => state = "waiting",
                Preparation::RequestDelay { reason, .. } => {
                    // A meeting may have been called while the model was thinking.
                    let started: bool = sqlx::query_scalar(
                        "SELECT EXISTS(SELECT FROM employee_plans p
                        JOIN opening_turns o ON o.project=p.consultation::text WHERE p.id=$1)",
                    )
                    .bind(plan)
                    .fetch_one(&mut **tx)
                    .await
                    .map_err(db_error)?;
                    if !started {
                        delay = Some(reason);
                        state = "waiting";
                    }
                }
                Preparation::Recall { query, .. } => {
                    // Keep only the search, not a second copy of private
                    // memories. Re-resolve visibility when building the prompt.
                    reading = Some(json!({"memory_query":query}));
                }
                Preparation::ReadMaterial { material, .. } => {
                    let available =
                        crate::project::read_for_job(tx, job.id, actor, material).await?;
                    reading = Some(json!({"material":material,"available":available}));
                }
                Preparation::Revisit { step, .. } => {
                    revisit = Some(step);
                }
                _ => return Err(StoreError::StaleVersion),
            }
            note
        }
        _ => return Err(StoreError::StaleVersion),
    };
    if note.trim().is_empty() || note.chars().count() > 8000 {
        return Err(StoreError::StaleVersion);
    }
    let mut selected = None;
    if let Some(value) = reading {
        selected = Some(job.steps + 1);
        sqlx::query("INSERT INTO preparation_readings(plan_id,step,reading) VALUES ($1,$2,$3)")
            .bind(plan)
            .bind(job.steps + 1)
            .bind(value)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
    } else if let Some(n) = revisit {
        selected = Some(n);
    }
    sqlx::query(
        "UPDATE employee_plans SET note=$2,delay_reason=$3,reading_step=$4,delay_granted=false,
        outcome=CASE WHEN $5='done' THEN 'done' END,closed_at=CASE WHEN $5='done' THEN now() END
        WHERE id=$1 AND premeeting AND closed_at IS NULL RETURNING id",
    )
    .bind(plan)
    .bind(&note)
    .bind(delay)
    .bind(selected)
    .bind(state)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    sqlx::query("UPDATE runtime_jobs SET state=$2,progress=$3 WHERE id=$1")
        .bind(job.id)
        .bind(state)
        .bind(note)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

/// A chair's completed first meeting releases outstanding requests for extra
/// time. Explicit manual pauses are not requests and stay paused.
pub(super) async fn after_meeting(tx: &mut Tx<'_>, job: Uuid) -> StoreResult<()> {
    sqlx::query("WITH released AS (
      UPDATE employee_plans p SET delay_reason=NULL
      FROM opening_turns chair JOIN projects project ON project.lead=chair.employment_id AND project.id::text=chair.project
      WHERE chair.id=$1 AND chair.state='done' AND chair.chair
        AND p.premeeting AND p.consultation=project.id AND p.closed_at IS NULL AND p.delay_reason IS NOT NULL
      RETURNING p.job_id)
      UPDATE runtime_jobs SET state='ready',steps=steps+1,queue_position=DEFAULT,updated_at=now()
      WHERE state='waiting' AND id IN (SELECT job_id FROM released)")
        .bind(job).execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}
