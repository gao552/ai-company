use crate::{repository::db_error, Database};
use ai_company_application::{
    context::ContextBuilder,
    ports::{StoreError, StoreResult},
    runtime::{Delegation, Job, Outcome, RunStatus, RuntimeStore, Step, Target, Work},
    task::{Proposal, TaskError},
};
use ai_company_domain::{identity::TaskId, task::Participant, AgentId, EmploymentId};
use async_trait::async_trait;
use sqlx::Row;
use uuid::Uuid;

async fn reports(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: EmploymentId,
) -> StoreResult<serde_json::Value> {
    sqlx::query_scalar("SELECT COALESCE(jsonb_agg(jsonb_build_object('id',e.id,'name',a.name,'position',p.title) ORDER BY e.id),'[]')
        FROM employments e JOIN agents a ON a.id=e.agent_id JOIN positions p ON p.id=e.position_id
        WHERE e.manager_employment_id=$1 AND e.status='active'")
        .bind(actor.into_uuid()).fetch_one(&mut **tx).await.map_err(db_error)
}

// Hold the parent and current roster stable until the proposals and checkpoint commit.
async fn delegate(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job: &Job,
    step: &Step,
) -> StoreResult<&'static str> {
    let (parent, pending): (Uuid, bool) = sqlx::query_as(
        "SELECT t.id,t.pending_kickoff IS NOT NULL
        FROM runtime_jobs j JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
        WHERE j.id=$1 AND j.purpose='plan' AND t.assignee=$2 AND t.state='working' FOR UPDATE OF t",
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    let reports: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM employments WHERE manager_employment_id=$1 AND status='active' FOR SHARE",
    )
    .bind(job.employment.into_uuid())
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    let value = serde_json::from_str(&step.progress).unwrap_or_default();
    let Ok(plan) = Delegation::validate(value, job.employment, &reports) else {
        return Ok("failed");
    };
    let brief = crate::task::load_brief(tx, parent).await?;
    let Ok(briefs) = plan.resolve_briefs(brief.as_ref()) else {
        return Ok("failed");
    };
    // Validate the entire batch before producing hiring requests or proposals.
    for (package, b) in plan.packages.iter().zip(&briefs) {
        if let Some(b) = b {
            match crate::task::validate_scope(tx, b, &package.objective, &package.criteria).await {
                Ok(()) => {}
                Err(TaskError::Store(err)) => return Err(err),
                Err(_) => return Ok("failed"),
            }
        }
    }
    let already_split: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE parent_id=$1)")
            .bind(parent)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
    if already_split {
        return Ok("waiting");
    }
    if plan.vacancies() {
        let agent: Uuid = sqlx::query_scalar(
            "SELECT agent_id FROM employments WHERE id=$1 AND status='active' FOR SHARE",
        )
        .bind(job.employment.into_uuid())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        // The parent row lock serializes concurrent plans and retries for this task.
        let mut roles = std::collections::BTreeMap::<&str, Vec<String>>::new();
        for package in &plan.packages {
            if let Target::Vacancy(role) = &package.owner {
                roles
                    .entry(role.trim())
                    .or_default()
                    .push(format!("{} — {}", package.objective, package.criteria));
            }
        }
        for (role, work) in roles {
            let pending:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM hiring_requests WHERE requester_employment_id=$1 AND related_task_id=$2 AND role_title=$3 AND status='pending')")
                .bind(job.employment.into_uuid()).bind(parent).bind(role).fetch_one(&mut **tx).await.map_err(db_error)?;
            if !pending {
                crate::employee::insert_hiring(
                    tx,
                    Uuid::new_v4(),
                    job.employment,
                    agent,
                    ai_company_application::employee::HiringRequestDraft {
                        key: None,
                        related_task_id: Some(TaskId::from_uuid(parent)),
                        role_title: role,
                        skills_required: role,
                        reason: &work.join("\n"),
                    },
                )
                .await?;
            }
        }
        return Ok("waiting");
    }
    if pending {
        return Ok("waiting");
    }
    for (package, brief) in plan.packages.into_iter().zip(briefs) {
        let Target::Report(id) = package.owner else {
            unreachable!()
        };
        crate::task::insert_proposal(
            TaskId::generate(),
            tx,
            Participant::Employee(job.employment),
            Proposal {
                parent: Some(TaskId::from_uuid(parent)),
                candidate: EmploymentId::from_uuid(id),
                objective: package.objective,
                criteria: package.criteria,
                dependencies: vec![],
            },
            brief,
        )
        .await
        .map_err(|e| match e {
            TaskError::Store(err) => err,
            _ => StoreError::StaleVersion,
        })?;
    }
    Ok("done")
}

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
                let (objective, criteria, version): (String, String, i32) = sqlx::query_as(
                    "SELECT objective,criteria,version
                     FROM tasks WHERE id=$1 FOR SHARE",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .ok_or(StoreError::StaleVersion)?;
                let brief = crate::task::load_brief(&mut tx, id).await?;
                let mut data =
                    ContextBuilder::assignment(work, &objective, &criteria, brief.as_ref());
                match work {
                    Work::Plan(_) => {
                        data["direct_reports"] = reports(&mut tx, actor).await?;
                        data["pending_kickoff"] = sqlx::query_scalar::<_, bool>(
                            "SELECT pending_kickoff IS NOT NULL FROM tasks WHERE id=$1",
                        )
                        .bind(id)
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(db_error)?
                        .into();
                    }
                    Work::Review(_) | Work::Reflect(_) => data["delivery"] = sqlx::query_scalar(
                        "SELECT to_jsonb(delivery) FROM tasks WHERE id=$1 AND state IN ('submitted','completed')",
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
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let roster = reports(&mut tx, actor).await?;
        sqlx::query(
            "UPDATE runtime_jobs j SET state='ready',
            prompt=CASE WHEN j.purpose='plan' THEN jsonb_set(j.prompt::jsonb,'{direct_reports}',$3)::text ELSE j.prompt END,
            updated_at=now(),queue_position=DEFAULT FROM scoped_runtime_jobs s
            WHERE j.id=$1 AND j.employment_id=$2 AND s.id=j.id
            AND j.state IN ('waiting','failed') RETURNING j.id",
        )
        .bind(id)
        .bind(actor.into_uuid())
        .bind(roster)
        .fetch_optional(&mut *tx)
        .await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        tx.commit().await.map_err(db_error)?;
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
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let state = match step.outcome {
            Outcome::Done | Outcome::Wait if job.purpose == "plan" => {
                delegate(&mut tx, job, step).await?
            }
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
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}
