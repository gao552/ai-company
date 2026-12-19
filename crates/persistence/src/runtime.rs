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
    let mut value = serde_json::from_str(&step.progress).unwrap_or_default();
    let context = serde_json::from_str(&job.prompt).unwrap_or_default();
    Delegation::inherit_whole(&mut value, &context);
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
    let mut created = Vec::new();
    for (package, brief) in plan.packages.into_iter().zip(briefs) {
        let Target::Report(id) = package.owner else {
            unreachable!()
        };
        let child = TaskId::generate();
        crate::task::insert_proposal(
            child,
            tx,
            Participant::Employee(job.employment),
            Proposal {
                parent: Some(TaskId::from_uuid(parent)),
                candidate: EmploymentId::from_uuid(id),
                objective: package.objective,
                criteria: package.criteria,
                dependencies: package.depends_on.iter().map(|&n| created[n]).collect(),
            },
            brief,
            false,
        )
        .await
        .map_err(|e| match e {
            TaskError::Store(err) => err,
            _ => StoreError::StaleVersion,
        })?;
        for (index, b) in package.bindings.into_iter().enumerate() {
            crate::delivery::insert_binding(
                tx,
                Participant::Employee(job.employment),
                child,
                ai_company_application::delivery::Binding {
                    expected: index as i32 + 1,
                    source: created[b.source].into_uuid(),
                    output: b.output,
                    input: b.input,
                    kind: b.kind,
                    required_at: b.required_at,
                },
            )
            .await?;
        }
        created.push(child);
    }
    Ok("done")
}

#[async_trait]
impl RuntimeStore for Database {
    async fn enqueue(&self, actor: EmploymentId, work: Work<'_>) -> StoreResult<Uuid> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (purpose, task) = work.scope();
        let (prompt, version) = match work {
            Work::Opening {
                summarize,
                source,
                topic,
                discussion,
                prior_jobs,
            } => (
                serde_json::json!({"opening":source,"summarize":summarize,"topic":topic,"prior":discussion,"prior_jobs":prior_jobs,
                    "direct_reports":reports(&mut tx, actor).await?}),
                None,
            ),
            Work::Meeting { topic, interface } => (
                serde_json::json!({"topic":topic,"interface":interface}),
                None,
            ),
            _ => {
                let id = task.unwrap().into_uuid();
                let (objective, criteria, version, autonomous, is_assignee): (
                    String,
                    String,
                    i32,
                    bool,
                    Option<bool>,
                ) = sqlx::query_as(
                    "SELECT objective,criteria,version,autonomous,assignee=$2
                     FROM tasks WHERE id=$1 FOR SHARE",
                )
                .bind(id)
                .bind(actor.into_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .ok_or(StoreError::StaleVersion)?;
                if autonomous && !matches!(work, Work::Reflect(_)) {
                    let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM autonomous_actions WHERE id=$1 AND version=$2 AND actor=$3 AND purpose=$4)
                        OR EXISTS(SELECT 1 FROM scoped_runtime_jobs WHERE task_id=$1 AND task_version=$2 AND employment_id=$3 AND purpose=$4)")
                        .bind(id).bind(version).bind(actor.into_uuid()).bind(purpose).fetch_one(&mut *tx).await.map_err(db_error)?;
                    if !allowed {
                        return Err(StoreError::StaleVersion);
                    }
                }
                if autonomous || matches!(work, Work::Execute(_)) {
                    // Callers racing to start the same task revision share one session.
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 15))")
                        .bind(id.to_string())
                        .execute(&mut *tx)
                        .await
                        .map_err(db_error)?;
                    if let Some(existing)=sqlx::query_scalar("SELECT id FROM scoped_runtime_jobs WHERE task_id=$1 AND employment_id=$2 AND purpose=$3 ORDER BY queue_position LIMIT 1")
                        .bind(id).bind(actor.into_uuid()).bind(purpose).fetch_optional(&mut *tx).await.map_err(db_error)? {
                        tx.commit().await.map_err(db_error)?;
                        return Ok(existing);
                    }
                }
                let brief = crate::task::load_brief(&mut tx, id).await?;
                let mut data =
                    ContextBuilder::assignment(work, &objective, &criteria, brief.as_ref());
                if autonomous && matches!(work, Work::Execute(_)) {
                    let training: Option<serde_json::Value> = sqlx::query_scalar(
                        "SELECT r.handbook FROM role_training r JOIN employments e
                         ON e.id=r.employment_id AND e.position_id=r.position_id
                         WHERE e.id=$1 AND e.status='active'",
                    )
                    .bind(actor.into_uuid())
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?;
                    if let Some(training) = training {
                        data["training"] = training;
                    }
                }
                if matches!(work, Work::Kickoff(_)) {
                    data = serde_json::json!({"objective":objective,"deliverables":brief.as_ref().map(|b| &b.outputs)});
                    data["summarize"] = (is_assignee == Some(true)).into();
                    if is_assignee == Some(true) {
                        data["direct_reports"] = reports(&mut tx, actor).await?;
                    }
                } else if autonomous {
                    data["delivery_keys"] = serde_json::json!(brief.as_ref().unwrap().outputs);
                    let contracts:Vec<(String,String,String,String)>=sqlx::query_as(
                        "SELECT direction,name,kind,phase FROM delivery_contracts WHERE task_id=$1 ORDER BY direction,name")
                        .bind(id).fetch_all(&mut *tx).await.map_err(db_error)?;
                    let mut interface = Vec::new();
                    let mut output_kinds = serde_json::Map::new();
                    for (direction, name, kind, phase) in contracts {
                        if direction == "output" {
                            output_kinds.insert(name.clone(), serde_json::json!(kind));
                            match kind.as_str() {
                                "artifact" => interface.push(format!(
                                    "交付字段 {name} 的契约类型为 artifact（制品引用，工作区产出同名或指定相对路径文件后由系统生成带路径/大小/SHA-256 的引用对象，无需内联二进制正文）。"
                                )),
                                "manifest" => interface.push(format!(
                                    "交付字段 {name} 的契约类型为 manifest（完整目录快照引用，系统自动捕获工作区全部文件并生成校验清单引用，无需内联目录全文）。"
                                )),
                                "git_ref" => interface.push(format!(
                                    "交付字段 {name} 的契约类型为 git_ref（JSON 对象 {{\"ref_type\":\"git_ref\",\"commit\":\"<提交哈希>\",\"branch\":\"<分支名>\"}}）。"
                                )),
                                _ => interface.push(format!(
                                    "交付字段 {name} 的 JSON 类型为 {kind}。单独要求的说明也须作为交付项写入 outputs。"
                                )),
                            }
                        } else if phase == "integrate" && kind == "integer" {
                            interface.push(format!("整数 {name} 在整合时提供。原文中引用该结果的位置只预留 {{{{{name}}}}}，无需猜值或等待。"));
                        } else {
                            interface.push(format!(
                                "输入字段 {name} 的类型为 {kind}，在 {phase} 阶段提供。"
                            ));
                        }
                    }
                    if !output_kinds.is_empty() {
                        data["output_kinds"] = serde_json::Value::Object(output_kinds);
                    }
                    if !interface.is_empty() {
                        if let Some(serde_json::Value::String(text)) = data.get_mut("work_prompt") {
                            text.push_str(&format!("\n\n交付接口：{}", interface.join(" ")));
                        } else {
                            data["interface"] = serde_json::json!(interface);
                        }
                    }
                    if matches!(work, Work::Execute(_) | Work::Integrate(_)) {
                        if let Some(answer)=sqlx::query_scalar::<_,String>("SELECT note FROM task_events WHERE task_id=$1 AND version=$2 AND action='resolve'")
                            .bind(id).bind(version).fetch_optional(&mut *tx).await.map_err(db_error)? {
                            if let Some(serde_json::Value::String(text))=data.get_mut("work_prompt") {
                                text.push_str(&format!("\n\n负责人对阻塞的答复：{answer}"));
                            } else {data["resolution"]=answer.into();}
                        }
                        let previous: Option<(String, i32, String, serde_json::Value)> =
                            sqlx::query_as(
                                "SELECT e.note,s.version,s.sha256,s.outputs
                                 FROM task_events e JOIN latest_submission s ON s.task_id=e.task_id
                                 WHERE e.task_id=$1 AND e.version=$2 AND e.action='return'",
                            )
                            .bind(id)
                            .bind(version)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(db_error)?;
                        if let Some((reason, sub_version, sha256, outputs)) = previous {
                            let summary =
                                ai_company_application::delivery::summarize_rework_submission(
                                    &reason,
                                    sub_version,
                                    &sha256,
                                    &outputs,
                                );
                            if let Some(serde_json::Value::String(text)) =
                                data.get_mut("work_prompt")
                            {
                                text.push_str(&format!(
                                    "\n\n退回意见与本人上次交付引用：{summary}"
                                ));
                                data["rework_ref"] = summary;
                            } else {
                                data["revision"] = summary;
                            }
                        }
                    }
                }
                match work {
                    Work::Unblock(_) => {
                        data["blocker"]=sqlx::query_scalar::<_,String>("SELECT note FROM task_events WHERE task_id=$1 AND action='block' ORDER BY version DESC LIMIT 1")
                            .bind(id).fetch_one(&mut *tx).await.map_err(db_error)?.into();
                    }
                    Work::Plan(_) => {
                        if autonomous {
                            data["minutes"]=sqlx::query_scalar::<_,String>("SELECT note FROM task_events WHERE task_id=$1 AND action='kickoff_minutes' ORDER BY version DESC LIMIT 1")
                                .bind(id).fetch_optional(&mut *tx).await.map_err(db_error)?.into();
                        }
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
                        data["deliveries"]=sqlx::query_scalar("SELECT COALESCE(jsonb_agg(jsonb_build_object('objective',objective,'delivery',delivery,'outputs',(SELECT outputs FROM latest_submission s WHERE s.task_id=tasks.id)) ORDER BY id),'[]')
                            FROM tasks WHERE parent_id=$1 AND state='completed'")
                            .bind(id).fetch_one(&mut *tx).await.map_err(db_error)?;
                    }
                    _ => {}
                }
                if matches!(work, Work::Execute(_) | Work::Integrate(_)) {
                    let values = crate::delivery::inputs(&mut tx, id, purpose)
                        .await?
                        .ok_or(StoreError::StaleVersion)?;
                    if values != serde_json::json!({}) {
                        if let Some(serde_json::Value::String(text)) = data.get_mut("work_prompt") {
                            text.push_str(&format!("\n\n已验收输入：{values}"));
                            data["resolved_inputs"] = values;
                        } else {
                            data["inputs"] = values;
                        }
                    }
                }
                if matches!(work, Work::Review(_)) {
                    let outputs: Option<serde_json::Value> = sqlx::query_scalar(
                        "SELECT outputs FROM latest_submission WHERE task_id=$1",
                    )
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?;
                    if let Some(o) = outputs {
                        data["outputs"] = o;
                    }
                }
                (data, Some(version))
            }
        };
        let id:Uuid=sqlx::query_scalar("INSERT INTO runtime_jobs(employment_id,prompt,meeting_turn,purpose,task_id,task_version)
            VALUES($1,$2,$3,$4,$5,$6) RETURNING id")
            .bind(actor.into_uuid()).bind(prompt.to_string()).bind(task.is_none()).bind(purpose)
            .bind(task.map(|id|id.into_uuid())).bind(version).fetch_one(&mut *tx).await.map_err(db_error)?;
        if purpose == "execute" {
            sqlx::query("UPDATE runtime_jobs j SET tool_session=old.tool_session FROM runtime_jobs old
                WHERE j.id=$1 AND old.task_id=j.task_id AND old.employment_id=j.employment_id
                AND old.purpose='execute' AND old.task_version=j.task_version-2
                AND EXISTS(SELECT 1 FROM task_events e WHERE e.task_id=j.task_id AND e.version=j.task_version AND e.action IN ('resolve','resume'))
                AND EXISTS(SELECT 1 FROM task_events e WHERE e.task_id=j.task_id AND e.version=j.task_version-1 AND e.action='block')")
                .bind(id).execute(&mut *tx).await.map_err(db_error)?;
        }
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
            "SELECT agent_id FROM ready_runtime_jobs j
            GROUP BY j.agent_id ORDER BY min(j.queue_position)",
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        Ok(rows.into_iter().map(AgentId::from_uuid).collect())
    }

    async fn next_job(&self, agent: AgentId) -> StoreResult<Option<Job>> {
        let row=sqlx::query("SELECT j.*,a.name,p.title FROM ready_runtime_jobs j JOIN employments e ON e.id=j.employment_id
            JOIN agents a ON a.id=e.agent_id JOIN positions p ON p.id=e.position_id
            WHERE e.agent_id=$1 AND e.status='active' ORDER BY (j.purpose='kickoff' OR EXISTS (SELECT 1 FROM runtime_jobs scheduled WHERE scheduled.id=j.id AND scheduled.meeting_id IS NOT NULL)) DESC,j.queue_position LIMIT 1")
            .bind(agent.into_uuid()).fetch_optional(self.pool()).await.map_err(db_error)?;
        Ok(row.map(|r| Job {
            id: r.get("id"),
            employment: EmploymentId::from_uuid(r.get("employment_id")),
            name: r.get("name"),
            position: r.get("title"),
            prompt: r.get("assignment"),
            progress: r.get("progress"),
            purpose: r.get("purpose"),
            steps: r.get("steps"),
        }))
    }

    async fn tool_session(&self, job: &Job) -> StoreResult<Option<Vec<u8>>> {
        sqlx::query_scalar("SELECT j.tool_session FROM runtime_jobs j JOIN scoped_runtime_jobs s ON s.id=j.id
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready' AND j.purpose=$4")
            .bind(job.id).bind(job.employment.into_uuid()).bind(job.steps).bind(&job.purpose)
            .fetch_optional(self.pool()).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)
    }

    async fn check_execution(&self, job: &Job) -> StoreResult<()> {
        sqlx::query("SELECT 1 FROM scoped_runtime_jobs WHERE id=$1 AND employment_id=$2 AND steps=$3 AND state='ready' AND purpose=$4")
            .bind(job.id).bind(job.employment.into_uuid()).bind(job.steps).bind(&job.purpose)
            .fetch_optional(self.pool()).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        Ok(())
    }

    async fn resume_execution(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()> {
        sqlx::query("UPDATE runtime_jobs j SET state='ready',updated_at=now(),queue_position=DEFAULT
            FROM scoped_runtime_jobs s WHERE j.id=s.id AND j.id=$1 AND j.employment_id=$2 AND j.purpose='execute'
            AND j.state IN ('waiting','failed') RETURNING j.id")
            .bind(id).bind(actor.into_uuid()).fetch_optional(self.pool()).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        Ok(())
    }

    async fn pause(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()> {
        sqlx::query("UPDATE runtime_jobs j SET state='waiting',steps=j.steps+1,updated_at=now()
            FROM scoped_runtime_jobs s WHERE j.id=s.id AND j.employment_id=$1 AND j.id=$2 AND j.purpose='execute' AND j.state='ready' RETURNING j.id")
            .bind(actor.into_uuid()).bind(id).fetch_optional(self.pool()).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        Ok(())
    }

    async fn work_files(
        &self,
        actor: EmploymentId,
        task: TaskId,
    ) -> StoreResult<serde_json::Value> {
        let rows=sqlx::query("SELECT j.id,j.state,j.progress,j.input_tokens,j.output_tokens,j.tool_session FROM runtime_jobs j JOIN scoped_runtime_jobs s ON j.id=s.id
            WHERE j.employment_id=$1 AND j.task_id=$2 AND j.purpose='execute' ORDER BY j.updated_at DESC")
            .bind(actor.into_uuid()).bind(task.into_uuid()).fetch_all(self.pool()).await.map_err(db_error)?;
        let mut runs = Vec::new();
        for row in rows {
            let bytes: Option<Vec<u8>> = row.get("tool_session");
            let files = match bytes {
                Some(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
                    .map_err(|e| StoreError::Database(Box::new(e)))?["files"]
                    .take(),
                None => serde_json::json!({}),
            };
            runs.push(serde_json::json!({"job_id":row.get::<Uuid,_>("id"),"state":row.get::<String,_>("state"),"result":row.get::<String,_>("progress"),"input_tokens":row.get::<i64,_>("input_tokens"),"output_tokens":row.get::<i64,_>("output_tokens"),"files":files}));
        }
        Ok(serde_json::Value::Array(runs))
    }

    async fn checkpoint_session(
        &self,
        job: &Job,
        step: &Step,
        session: Option<&[u8]>,
    ) -> StoreResult<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let state = match step.outcome {
            Outcome::Done | Outcome::Wait if job.purpose == "plan" => {
                delegate(&mut tx, job, step).await?
            }
            Outcome::Done if matches!(job.purpose.as_str(), "execute" | "review") => {
                let reply =
                    serde_json::from_str::<serde_json::Value>(&step.progress).unwrap_or_default();
                let repeat=match reply["action"].as_str() {
                    Some(action @ ("return"|"block"))=>sqlx::query_scalar::<_,bool>(
                        "SELECT EXISTS(SELECT 1 FROM runtime_jobs j JOIN task_events e ON e.task_id=j.task_id
                         JOIN tasks t ON t.id=j.task_id AND t.autonomous
                         WHERE j.id=$1 AND e.action=$2 AND e.note=$3 AND e.version=j.task_version-1
                         AND ($2='block' OR (SELECT sha256 FROM latest_submission WHERE task_id=j.task_id)=
                            (SELECT sha256 FROM task_submissions WHERE task_id=j.task_id AND version=e.version-1)))")
                        .bind(job.id).bind(action).bind(reply["progress"].as_str()).fetch_one(&mut *tx).await.map_err(db_error)?,
                    _=>false
                };
                if repeat {
                    "waiting"
                } else {
                    "done"
                }
            }
            Outcome::Continue => "ready",
            Outcome::Wait => "waiting",
            Outcome::Done => "done",
            Outcome::Failed => "failed",
        };
        sqlx::query(
            "UPDATE runtime_jobs j SET state=$4,progress=$5,steps=j.steps+1,queue_position=DEFAULT,
            input_tokens=j.input_tokens+$6,output_tokens=j.output_tokens+$7,updated_at=now(),tool_session=COALESCE($8,j.tool_session)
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
        .bind(session)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}
