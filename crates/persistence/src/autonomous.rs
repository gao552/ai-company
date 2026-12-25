//! Reconcile persisted state after each scheduler wake, including server restarts.
use crate::{repository::db_error, Database};
use ai_company_application::{
    delivery::Outputs,
    ports::{StoreError, StoreResult},
    runtime::{RuntimeStore, Work},
    task::{Result, TaskError, TaskService},
};
use ai_company_domain::{
    identity::TaskId,
    task::{Action, Participant},
    EmploymentId,
};
use sqlx::Row;
use uuid::Uuid;

// Only a scheduler attempt with a committed failure is safe to consider. A
// failed tool turn can have external effects even without a terminal event.
// The operations view uses this same query for its next retry time.
pub(super) const AUTO_RECOVERY: &str = "
    SELECT j.id,j.steps,j.updated_at + CASE j.failures
        WHEN 1 THEN interval '2 seconds' WHEN 2 THEN interval '10 seconds'
        WHEN 3 THEN interval '30 seconds' END AS retry_at
    FROM runtime_jobs j
    JOIN restartable_jobs r ON r.id=j.id
    JOIN job_projects x ON x.id=j.id
    LEFT JOIN project_usage u ON u.project_id=x.project_id
    WHERE j.state='failed' AND j.failures BETWEEN 1 AND 3 AND j.recovery_attempt IS NULL
      AND (x.project_id IS NULL OR u.enabled)
      AND EXISTS (SELECT FROM work_attempts a
          WHERE a.job_id=j.id AND a.step=j.steps AND a.started_at IS NOT NULL
            AND a.job_state='failed' AND a.action='failed'
            AND a.outcome IN ('failed','timeout','runtime_error')
            AND NOT EXISTS (SELECT FROM work_tool_calls c WHERE c.attempt_id=a.id))";

impl Database {
    async fn recover_failed_jobs(&self) -> StoreResult<()> {
        // Compare the seat and step again in case an explicit retry won the race.
        sqlx::query(&format!(
            "UPDATE runtime_jobs j SET state='ready',queue_position=DEFAULT,updated_at=now()
             FROM ({AUTO_RECOVERY}) retry
             WHERE j.id=retry.id AND j.steps=retry.steps AND j.state='failed'
               AND j.owner_request IS NULL AND j.recovery_attempt IS NULL AND retry.retry_at<=now()"
        ))
        .execute(self.pool())
        .await
        .map_err(db_error)?;
        Ok(())
    }

    pub async fn advance_deliveries(&self) -> StoreResult<()> {
        self.schedule_meetings().await?;
        crate::input_delivery::reconcile(self.pool(), None).await?;
        // Keep the idle poll cheap. Resolve project quotas and restartability
        // only if a failed seat could be due for recovery.
        let epoch = std::env::var("AI_COMPANY_EXECUTION_EPOCH").ok();
        let (changed,failed):(bool,bool)=sqlx::query_as("SELECT EXISTS(SELECT FROM runtime_jobs j
            JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
            LEFT JOIN project_automation a ON a.project_id=t.project_id
            WHERE j.state='waiting' AND j.purpose IN ('unblock','integrate')
            AND j.reviewed_conditions IS NOT NULL AND j.owner_request IS NULL AND NOT coalesce(a.paused,false)
            AND j.reviewed_conditions IS DISTINCT FROM task_review_conditions(t.id,$1)),
            EXISTS(SELECT FROM runtime_jobs WHERE state='failed' AND failures BETWEEN 1 AND 3
                AND owner_request IS NULL AND recovery_attempt IS NULL AND updated_at<=now()-interval '2 seconds')")
            .bind(epoch.as_deref()).fetch_one(self.pool()).await.map_err(db_error)?;
        if failed {
            self.recover_failed_jobs().await?;
        }
        if changed {
            sqlx::query(
                "UPDATE runtime_jobs j SET state='ready',queue_position=DEFAULT,updated_at=now()
            FROM tasks t JOIN project_usage u ON u.project_id=t.project_id
            WHERE j.task_id=t.id AND j.task_version=t.version AND u.enabled
              AND j.state='waiting' AND j.purpose IN ('unblock','integrate')
              AND j.reviewed_conditions IS NOT NULL AND j.owner_request IS NULL
              AND j.reviewed_conditions IS DISTINCT FROM task_review_conditions(t.id,$1)
              AND EXISTS(SELECT FROM restartable_jobs a WHERE a.id=j.id)",
            )
            .bind(epoch.as_deref())
            .execute(self.pool())
            .await
            .map_err(db_error)?;
        }
        let rows = sqlx::query(
            "SELECT a.* FROM autonomous_actions a WHERE NOT EXISTS (
               SELECT 1 FROM hiring_requests h JOIN role_training r ON r.request_id=h.id
               WHERE h.related_task_id=a.id AND h.status='pending')",
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        for row in rows {
            let id = row.get::<Uuid, _>("id");
            let version = row.get("version");
            let actor = EmploymentId::from_uuid(row.get("actor"));
            let purpose = row.get("purpose");
            let result = self
                .advance_delivery(
                    TaskId::from_uuid(id),
                    version,
                    actor,
                    purpose,
                    row.get("progress"),
                )
                .await;
            match result {
                Ok(()) | Err(TaskError::Store(StoreError::StaleVersion)) => {}
                Err(TaskError::Store(e)) => return Err(e),
                Err(e) => {
                    // Allow one automatic employee self-correction when a submission fails
                    // contract validation; keep it failed if retry still fails.
                    if let Some(job) = row.get::<Option<Uuid>, _>("job") {
                        const RETRY_NOTE: &str = "交付校验未通过：提交内容不符合交付契约（请检查交付项原名、JSON 整数/文本类型及完整性），请修正后重新提交完整 JSON。";
                        let retried = if matches!(e, TaskError::Invalid)
                            && matches!(purpose, "execute" | "integrate")
                        {
                            sqlx::query_scalar::<_, Uuid>(
                                "UPDATE runtime_jobs SET state='ready',progress=$2,updated_at=now(),queue_position=DEFAULT
                                 WHERE id=$1 AND state='done' AND steps <= 1 RETURNING id",
                            )
                            .bind(job)
                            .bind(RETRY_NOTE)
                            .fetch_optional(self.pool())
                            .await
                            .map_err(db_error)?
                            .is_some()
                        } else {
                            false
                        };
                        if !retried {
                            sqlx::query(
                                "UPDATE runtime_jobs SET state='failed' WHERE id=$1 AND state='done'",
                            )
                            .bind(job)
                            .execute(self.pool())
                            .await
                            .map_err(db_error)?;
                        }
                    }
                    tracing::warn!(%id,version,purpose,error=%e,"autonomous task transition refused");
                }
            }
        }
        Ok(())
    }

    // The reviewer already accepted the complete deliverable. Preserve its bytes except
    // for named integer slots. No additional model turn is needed to reproduce it.
    async fn whole_submission(
        &self,
        id: TaskId,
        version: i32,
    ) -> Result<Option<(String, Outputs)>> {
        let row = sqlx::query(
            "SELECT c.delivery,s.outputs FROM whole_assignments w
            JOIN tasks c ON c.id=w.id AND c.state='completed'
            JOIN latest_submission s ON s.task_id=c.id
            JOIN task_events event ON event.task_id=w.parent_id AND event.version=$2
            WHERE w.parent_id=$1 AND event.action NOT IN ('return','iterate','iteration_requested')
            AND NOT EXISTS(SELECT FROM forwarded_inputs WHERE target=$1 AND required_at='delivery')
            AND NOT EXISTS(SELECT 1 FROM task_bindings b WHERE b.target=$1
                AND (b.kind<>'integer' OR (b.required_at='integrate' AND NOT EXISTS(
                    SELECT 1 FROM jsonb_each_text(s.outputs) o
                    WHERE strpos(o.value,'{{'||b.input_name||'}}')>0))))",
        )
        .bind(id.into_uuid())
        .bind(version)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some((
            row.get("delivery"),
            row.get::<sqlx::types::Json<Outputs>, _>("outputs").0,
        )))
    }

    async fn fill_inputs(&self, id: TaskId, outputs: &mut Outputs) -> Result<()> {
        let values: Vec<(String, i64)> = sqlx::query_as(
            "SELECT input_name,value::bigint FROM resolved_inputs
            WHERE target=$1 AND required_at='integrate' AND kind='integer' AND value IS NOT NULL",
        )
        .bind(id.into_uuid())
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        for (name, value) in values {
            let marker = format!("{{{{{name}}}}}");
            for output in outputs.values_mut() {
                if let serde_json::Value::String(text) = output {
                    *text = text.replace(&marker, &value.to_string());
                }
            }
        }
        Ok(())
    }

    async fn advance_delivery(
        &self,
        id: TaskId,
        version: i32,
        actor: EmploymentId,
        purpose: &str,
        progress: Option<&str>,
    ) -> Result<()> {
        let svc = TaskService::new(self, Participant::Employee(actor));
        let action = match purpose {
            "accept" => Action::Accept,
            "minutes" => Action::RecordKickoff(
                sqlx::query_scalar("SELECT string_agg(name || ' ' || progress, E'\\n' ORDER BY ordinal)
                    FROM kickoff_speakers WHERE id=$1 AND version=$2 HAVING count(*)=count(*) FILTER (WHERE state='done')")
                    .bind(id.into_uuid()).bind(version).fetch_optional(self.pool()).await.map_err(db_error)?
                    .ok_or(StoreError::StaleVersion)?,
            ),
            _ if progress.is_none() => {
                let work = match purpose {
                    "kickoff" => Work::Kickoff(id),
                    "plan" => Work::Plan(id),
                    "execute" => Work::Execute(id),
                    "review" => Work::Review(id),
                    "unblock" => Work::Unblock(id),
                    "integrate" => {
                        if let Some((summary, mut outputs)) =
                            self.whole_submission(id, version).await?
                        {
                            self.fill_inputs(id, &mut outputs).await?;
                            svc.submit(id, version, summary, outputs).await?;
                            return Ok(());
                        }
                        if let Some((summary, outputs)) =
                            self.reviewed_submission(id, version, actor).await?
                        {
                            match svc.submit(id, version, summary, outputs).await {
                                Ok(_) => return Ok(()),
                                // A reference that no longer validates needs real integration.
                                Err(TaskError::Invalid) => {}
                                Err(e) => return Err(e),
                            }
                        }
                        Work::Integrate(id)
                    }
                    _ => unreachable!(),
                };
                self.enqueue(actor, work).await?;
                return Ok(());
            }
            _ => {
                let mut data: serde_json::Value =
                    serde_json::from_str(progress.unwrap()).map_err(|_| TaskError::Invalid)?;
                let summary = data["progress"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or(TaskError::Invalid);
                if purpose == "unblock" && data["action"] == "resolve" {
                    Action::Resolve(summary?)
                } else if purpose == "execute" && data["action"] == "block" {
                    Action::Block(summary?)
                } else if purpose == "review" {
                    if !data.as_object().is_some_and(|fields| {
                        fields.keys().all(|k| matches!(k.as_str(), "action" | "progress")
                            || (k == "reuse" && data["action"] == "approve"
                                && ai_company_application::delivery::matches_kind(&data["reuse"], "text")))
                    }) {
                        return Err(TaskError::Invalid);
                    }
                    match data["action"].as_str() {
                        Some("approve") if data.get("progress").is_none() || summary.is_ok() => {
                            Action::Approve(summary.ok())
                        }
                        Some("return") => Action::Return(summary?),
                        _ => return Err(TaskError::Invalid),
                    }
                } else {
                    let summary = summary?;
                    if purpose=="execute" && sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM resolved_inputs WHERE target=$1 AND value IS NULL)")
                        .bind(id.into_uuid()).fetch_one(self.pool()).await.map_err(db_error)? {
                        return Ok(());
                    }
                    let mut outputs = serde_json::from_value(data["outputs"].take())
                        .map_err(|_| TaskError::Invalid)?;
                    self.fill_inputs(id, &mut outputs).await?;
                    let verification = serde_json::from_value(data["verification"].take()).map_err(|_|TaskError::Invalid)?;
                    svc.submit_checked(id, version, summary, outputs, verification).await?;
                    return Ok(());
                }
            }
        };
        svc.change(id, version, action).await?;
        Ok(())
    }
}
