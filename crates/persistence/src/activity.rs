//! Public operational metadata only. A committed checkpoint and its history
//! are written in the same transaction, including private reading turns.
use crate::{repository::db_error, Database};
use ai_company_application::{
    action,
    ports::{StoreError, StoreResult},
    runtime::{Job, Outcome, Step},
};
use chrono::{DateTime, Utc};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

fn scope(job: &Job) -> &str {
    if job.study().is_some() {
        "study"
    } else if job.is_knowledge() {
        "knowledge"
    } else {
        &job.purpose
    }
}

fn decision(job: &Job, step: &Step) -> (&'static str, &'static str) {
    let outcome = match step.outcome {
        Outcome::Done => "done",
        Outcome::Continue => "continue",
        Outcome::Wait => "wait",
        Outcome::Failed => "failed",
        Outcome::Coordinate => "coordinate",
        Outcome::FollowUp => "follow_up",
    };
    // Never export arbitrary model strings, knowledge queries or notes.
    let mut name = outcome;
    if matches!(step.outcome, Outcome::Coordinate | Outcome::Done) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&step.progress) {
            if let Some(a) = v["action"].as_str() {
                if let Some(valid) = action::available(job).into_iter().find(|n| *n == a) {
                    name = valid;
                } else if matches!(job.purpose.as_str(), "review" | "execute" | "unblock") {
                    name = match a {
                        "approve" => "approve",
                        "return" => "return",
                        "block" => "block",
                        "resolve" => "resolve",
                        _ => outcome,
                    };
                }
            } else if job.purpose == "plan" && v["packages"].is_array() {
                name = "delegate";
            }
        }
    }
    (name, outcome)
}

// A tool without a terminal signal has an unknown result, even on a successful turn.
async fn close_tools(
    tx: &mut Transaction<'_, Postgres>,
    attempt: Uuid,
    reason: &str,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE work_tool_calls SET finished_at=clock_timestamp(),outcome=$2
        WHERE attempt_id=$1 AND finished_at IS NULL",
    )
    .bind(attempt)
    .bind(reason)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

// Only project jobs have an owner recovery channel. Hold a failed tool
// turn even if a receipt arrived: its effects may precede the checkpoint.
async fn hold_tool_recovery(tx: &mut Transaction<'_, Postgres>, ids: &[Uuid]) -> StoreResult<()> {
    sqlx::query(
        "UPDATE runtime_jobs j SET state='failed',recovery_attempt=a.id
         FROM work_attempts a
         WHERE a.id=ANY($1) AND a.job_id=j.id AND j.recovery_attempt IS NULL
         AND ((a.outcome IN ('interrupted','checkpoint_error') AND j.state='ready' AND a.step=j.steps+1)
            OR (j.state=a.job_state AND a.step=j.steps AND (j.state IN ('failed','ready')
               OR (j.state='waiting' AND a.action='wait' AND j.purpose IN ('execute','integrate')))))
         AND EXISTS (SELECT FROM work_tool_calls c WHERE c.attempt_id=a.id
            AND c.tool NOT IN ('list','read','result','read_image','inspect_images','read_context','coordination',
              'read_evidence','read_file','list_files','view_image','search_files','read_shared_file',
              'imageView','webSearch','grep','glob','search','fetch','think','denied')
            AND c.outcome NOT IN ('denied','unavailable','invalid_input')
            AND (a.job_state IS NULL OR a.job_state='failed' OR c.outcome IN ('unknown','interrupted','timeout')))
         AND EXISTS (SELECT FROM job_projects x WHERE x.id=j.id AND x.project_id IS NOT NULL)",
    )
    .bind(ids)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

impl Database {
    /// One automatic dispatcher per company. Close receipts and block replay atomically.
    pub async fn interrupt_unfinished_work(&self) -> StoreResult<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE work_attempts SET finished_at=clock_timestamp(),outcome='interrupted'
             WHERE finished_at IS NULL RETURNING id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        if !ids.is_empty() {
            sqlx::query(
                "UPDATE work_tool_calls SET finished_at=clock_timestamp(),outcome='interrupted'
                WHERE attempt_id=ANY($1) AND finished_at IS NULL",
            )
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
            hold_tool_recovery(&mut tx, &ids).await?;
        }
        tx.commit().await.map_err(db_error)
    }

    pub async fn start_attempt(&self, job: &Job) -> StoreResult<Self> {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO work_attempts(job_id,step,scope,started_at)
            SELECT id,steps+1,$4,clock_timestamp() FROM scoped_runtime_jobs
            WHERE id=$1 AND employment_id=$2 AND steps=$3 AND state='ready' RETURNING id",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .bind(scope(job))
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        let mut bound = self.clone();
        bound.attempt = Some(id);
        Ok(bound)
    }

    pub async fn abandon_attempt(&self, reason: &'static str) -> StoreResult<()> {
        let Some(id) = self.attempt else {
            return Ok(());
        };
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        sqlx::query(
            "UPDATE work_attempts SET outcome=$2,finished_at=clock_timestamp()
            WHERE id=$1 AND finished_at IS NULL",
        )
        .bind(id)
        .bind(reason)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        close_tools(&mut tx, id, "interrupted").await?;
        if reason == "checkpoint_error" {
            hold_tool_recovery(&mut tx, &[id]).await?;
        }
        tx.commit().await.map_err(db_error)
    }

    pub async fn tool_started(&self, id: Uuid, tool: &str, at: DateTime<Utc>) -> StoreResult<()> {
        let Some(attempt) = self.attempt else {
            return Ok(());
        };
        let name = match tool {
            "list"
            | "read"
            | "write"
            | "edit"
            | "shell"
            | "result"
            | "read_image"
            | "inspect_images"
            | "read_context"
            | "coordination"
            | "read_evidence"
            | "read_file"
            | "write_file"
            | "edit_file"
            | "list_files"
            | "view_image"
            | "search_files"
            | "read_shared_file"
            | "run_python"
            | "commandExecution"
            | "fileChange"
            | "imageView"
            | "mcpToolCall"
            | "webSearch"
            | "collabAgentToolCall"
            | "bash"
            | "pwsh"
            | "grep"
            | "glob"
            | "search"
            | "fetch"
            | "execute"
            | "move"
            | "delete"
            | "think"
            | "denied" => tool,
            _ => "other",
        };
        sqlx::query(
            "INSERT INTO work_tool_calls(id,attempt_id,tool,started_at) VALUES($1,$2,$3,$4)",
        )
        .bind(id)
        .bind(attempt)
        .bind(name)
        .bind(at)
        .execute(self.pool())
        .await
        .map_err(db_error)?;
        Ok(())
    }

    pub async fn tool_finished(
        &self,
        id: Uuid,
        status: &'static str,
        exit: Option<i32>,
        at: DateTime<Utc>,
    ) -> StoreResult<()> {
        let Some(attempt) = self.attempt else {
            return Ok(());
        };
        sqlx::query(
            "UPDATE work_tool_calls SET finished_at=$3,outcome=$4,exit_code=$5
             WHERE id=$1 AND attempt_id=$2 AND finished_at IS NULL",
        )
        .bind(id)
        .bind(attempt)
        .bind(at)
        .bind(status)
        .bind(exit)
        .execute(self.pool())
        .await
        .map_err(db_error)?;
        Ok(())
    }

    pub(super) async fn record_step(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        job: &Job,
        step: &Step,
        failure: Option<&'static str>,
    ) -> StoreResult<()> {
        let (name, outcome) = decision(job, step);
        let result = failure.unwrap_or(outcome);
        // Non-dispatcher API calls have no observed start time.
        let id:Uuid=sqlx::query_scalar("INSERT INTO work_attempts(id,job_id,step,scope,finished_at,action,outcome,job_state,input_tokens,output_tokens)
            SELECT coalesce($1,gen_random_uuid()),id,$3,$4,clock_timestamp(),$5,$6,state,$7,$8 FROM runtime_jobs WHERE id=$2
            ON CONFLICT(id) DO UPDATE SET finished_at=excluded.finished_at,action=excluded.action,
                outcome=excluded.outcome,job_state=excluded.job_state,input_tokens=excluded.input_tokens,output_tokens=excluded.output_tokens
            WHERE work_attempts.job_id=excluded.job_id AND work_attempts.step=excluded.step AND work_attempts.finished_at IS NULL
            RETURNING id")
            .bind(self.attempt).bind(job.id).bind(job.steps+1).bind(scope(job))
            .bind(name).bind(result).bind(step.input_tokens).bind(step.output_tokens)
            .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        if self.attempt.is_some() {
            close_tools(
                tx,
                id,
                match result {
                    "timeout" => "timeout",
                    "failed" | "runtime_error" => "interrupted",
                    _ => "unknown",
                },
            )
            .await?;
            hold_tool_recovery(tx, &[id]).await?;
        }
        Ok(())
    }
}
