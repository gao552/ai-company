use crate::{repository::db_error, Database};
use ai_company_application::{
    ports::{StoreError, StoreResult},
    runtime::{Job, Outcome, RunStatus, RuntimeStore, Step, Work},
};
use ai_company_domain::{AgentId, EmploymentId};
use async_trait::async_trait;
use sqlx::Row;
use uuid::Uuid;

#[async_trait]
impl RuntimeStore for Database {
    async fn enqueue(&self, actor: EmploymentId, work: Work<'_>) -> StoreResult<Uuid> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (purpose, task) = work.scope();
        let (prompt, version) = match work {
            Work::Meeting { topic, interface } => (
                serde_json::json!({"topic":topic,"interface":interface}),
                None,
            ),
            _ => {
                let id = task.unwrap().into_uuid();
                let (mut data, version): (serde_json::Value, i32) = sqlx::query_as(
                    "SELECT jsonb_build_object('objective',objective,'criteria',criteria),version
                     FROM tasks WHERE id=$1 FOR SHARE",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .ok_or(StoreError::StaleVersion)?;
                match work {
                    Work::Plan(_) => {
                        data["direct_reports"]=sqlx::query_scalar("SELECT COALESCE(jsonb_agg(jsonb_build_object('name',a.name,'position',p.title)),'[]')
                            FROM employments e JOIN agents a ON a.id=e.agent_id JOIN positions p ON p.id=e.position_id
                            WHERE e.manager_employment_id=$1 AND e.status='active'")
                            .bind(actor.into_uuid()).fetch_one(&mut *tx).await.map_err(db_error)?;
                    }
                    Work::Review(_) => data["delivery"] = sqlx::query_scalar(
                        "SELECT to_jsonb(delivery) FROM tasks WHERE id=$1 AND state='submitted'",
                    )
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
                    .ok_or(StoreError::StaleVersion)?,
                    Work::Integrate(_) => {
                        data["deliveries"]=sqlx::query_scalar("SELECT COALESCE(jsonb_agg(jsonb_build_object('objective',objective,'delivery',delivery) ORDER BY id),'[]')
                            FROM tasks WHERE parent_id=$1 AND state='completed'")
                            .bind(id).fetch_one(&mut *tx).await.map_err(db_error)?;
                    }
                    _ => {}
                }
                (data, Some(version))
            }
        };
        let id:Uuid=sqlx::query_scalar("INSERT INTO runtime_jobs(employment_id,prompt,meeting_turn,purpose,task_id,task_version)
            VALUES($1,$2,$3,$4,$5,$6) RETURNING id")
            .bind(actor.into_uuid()).bind(prompt.to_string()).bind(task.is_none()).bind(purpose)
            .bind(task.map(|id|id.into_uuid())).bind(version).fetch_one(&mut *tx).await.map_err(db_error)?;
        sqlx::query("SELECT id FROM scoped_runtime_jobs WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::StaleVersion)?;
        tx.commit().await.map_err(db_error)?;
        Ok(id)
    }

    async fn resume(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()> {
        sqlx::query(
            "UPDATE runtime_jobs j SET state='ready',
            updated_at=now(),queue_position=DEFAULT FROM scoped_runtime_jobs s
            WHERE j.id=$1 AND j.employment_id=$2 AND s.id=j.id
            AND j.state IN ('waiting','failed') RETURNING j.id",
        )
        .bind(id)
        .bind(actor.into_uuid())
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        Ok(())
    }

    async fn status(&self, actor: EmploymentId, id: Uuid) -> StoreResult<Option<RunStatus>> {
        let row = sqlx::query(
            "SELECT j.* FROM runtime_jobs j JOIN employments e ON e.id=j.employment_id
            WHERE e.id=$1 AND e.status='active' AND j.id=$2",
        )
        .bind(actor.into_uuid())
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        Ok(row.map(|r| RunStatus {
            state: r.get("state"),
            progress: r.get("progress"),
            steps: r.get("steps"),
            input_tokens: r.get("input_tokens"),
            output_tokens: r.get("output_tokens"),
        }))
    }

    async fn ready_agents(&self) -> StoreResult<Vec<AgentId>> {
        let rows: Vec<Uuid> = sqlx::query_scalar(
            "SELECT agent_id FROM scoped_runtime_jobs j
            WHERE j.state='ready' GROUP BY j.agent_id ORDER BY min(j.queue_position)",
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        Ok(rows.into_iter().map(AgentId::from_uuid).collect())
    }

    async fn next_job(&self, agent: AgentId) -> StoreResult<Option<Job>> {
        let row=sqlx::query("SELECT j.*,a.name,p.title FROM scoped_runtime_jobs j JOIN employments e ON e.id=j.employment_id
            JOIN agents a ON a.id=e.agent_id JOIN positions p ON p.id=e.position_id
            WHERE e.agent_id=$1 AND e.status='active' AND j.state='ready' ORDER BY j.queue_position LIMIT 1")
            .bind(agent.into_uuid()).fetch_optional(self.pool()).await.map_err(db_error)?;
        Ok(row.map(|r| Job {
            id: r.get("id"),
            employment: EmploymentId::from_uuid(r.get("employment_id")),
            name: r.get("name"),
            position: r.get("title"),
            prompt: r.get("prompt"),
            progress: r.get("progress"),
            purpose: r.get("purpose"),
            steps: r.get("steps"),
        }))
    }

    async fn checkpoint(&self, job: &Job, step: &Step) -> StoreResult<()> {
        let state = match step.outcome {
            Outcome::Continue => "ready",
            Outcome::Wait => "waiting",
            Outcome::Done => "done",
            Outcome::Failed => "failed",
        };
        sqlx::query(
            "UPDATE runtime_jobs j SET state=$4,progress=$5,steps=j.steps+1,queue_position=DEFAULT,
            input_tokens=j.input_tokens+$6,output_tokens=j.output_tokens+$7,updated_at=now()
            FROM scoped_runtime_jobs s WHERE s.id=j.id
            AND j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready' RETURNING j.id",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .bind(state)
        .bind(&step.progress)
        .bind(step.input_tokens)
        .bind(step.output_tokens)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        Ok(())
    }
}
