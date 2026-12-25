use crate::{repository::db_error, Database};
use ai_company_application::{
    context::ContextBuilder,
    ports::{StoreError, StoreResult},
    runtime::{Delegation, Job, Outcome, RunStatus, RuntimeStore, Step, Target, Vacancy, Work},
    task::{Proposal, TaskError},
};
use ai_company_domain::{identity::TaskId, task::Participant, AgentId, EmploymentId};
use async_trait::async_trait;
use sqlx::Row;
use uuid::Uuid;

async fn reports(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    actor: EmploymentId,
    task: Option<Uuid>,
) -> StoreResult<serde_json::Value> {
    sqlx::query_scalar("SELECT COALESCE(jsonb_agg(jsonb_build_object('id',e.id,'name',a.name,'position',p.title) ORDER BY e.id),'[]')
        FROM employments e JOIN agents a ON a.id=e.agent_id JOIN positions p ON p.id=e.position_id
        WHERE e.id IN (SELECT task_reports($2,$1)) AND e.status='active'")
        .bind(actor.into_uuid()).bind(task).fetch_one(&mut **tx).await.map_err(db_error)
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
        "SELECT id FROM employments WHERE id IN (SELECT task_recipients($2,$1)) AND status='active' FOR SHARE",
    )
    .bind(job.employment.into_uuid()).bind(parent)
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
        let mut roles = std::collections::BTreeMap::<&str, (&Vacancy, Vec<String>)>::new();
        for package in &plan.packages {
            if let Target::Vacancy(role) = &package.owner {
                roles
                    .entry(role.title())
                    .or_insert_with(|| (role, Vec::new()))
                    .1
                    .push(if package.criteria.trim().is_empty() {
                        package.objective.clone()
                    } else {
                        format!("{} — {}", package.objective, package.criteria)
                    });
            }
        }
        for (role, (vacancy, work)) in roles {
            let detail = match vacancy {
                Vacancy::Defined(def) => Some(def),
                Vacancy::Title(_) => None,
            };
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
                        responsibilities: detail.map(|d| d.responsibilities.as_str()),
                        skills_required: detail.map_or(role, |d| &d.skills_required),
                        reason: detail.map_or(&work.join("\n"), |d| &d.reason),
                    },
                    "task",
                )
                .await?;
            }
        }
        return Ok("waiting");
    }
    if pending {
        return Ok("waiting");
    }
    if plan.follow_up.is_some() && !context["delivery_keys"].is_array() {
        return Ok("failed");
    }
    let mut created = Vec::new();
    let mut transfers = Vec::new();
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
        if !package.forward_inputs.is_empty() {
            transfers.push((child, package.forward_inputs));
        }
        created.push(child);
    }
    // Whole-delegation inheritance is determined only after all siblings exist.
    for (child, inputs) in transfers {
        crate::input_transfer::forward(
            tx,
            parent,
            job.employment.into_uuid(),
            child.into_uuid(),
            &inputs,
        )
        .await?;
    }
    if context["delivery_keys"].is_array() {
        crate::input_reminders::after_plan(tx, parent, job.employment.into_uuid()).await?;
    }
    if let Some(follow_up) = plan.follow_up {
        let plan = follow_up
            .into_plan(Some(parent))
            .ok_or(StoreError::StaleVersion)?;
        crate::agenda::insert(tx, job.employment, &plan)
            .await?
            .ok_or(StoreError::StaleVersion)?;
    }
    Ok("done")
}

#[async_trait]
impl RuntimeStore for Database {
    async fn assistance_requests(
        &self,
        owner: ai_company_domain::HumanId,
    ) -> ai_company_application::employee::Result<serde_json::Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        crate::employee::require_owner(&mut tx, owner).await?;
        let items = sqlx::query_scalar(
            "SELECT coalesce(jsonb_agg(jsonb_build_object('id',j.id,'employee',j.employment_id,
                'task_id',j.task_id,'step',j.steps,'request',j.owner_request,'access_kind',j.access_kind) ORDER BY j.updated_at),'[]')
             FROM runtime_jobs j JOIN scoped_runtime_jobs s ON s.id=j.id WHERE j.owner_request IS NOT NULL")
            .fetch_one(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(items)
    }

    async fn answer_assistance(
        &self,
        owner: ai_company_domain::HumanId,
        job: Uuid,
        step: i64,
        completed: bool,
    ) -> ai_company_application::employee::Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        crate::employee::require_owner(&mut tx, owner).await?;
        let receipt = if completed {
            "所有者已确认完成所请求的操作，实际可用性需在当前环境核实。"
        } else {
            "所有者未能完成所请求的操作，原有授权范围不变。"
        };
        sqlx::query(
            "UPDATE runtime_jobs j SET state='ready',owner_request=NULL,queue_position=DEFAULT,
                 updated_at=now(),progress=j.progress || chr(10) || $3
             FROM scoped_runtime_jobs s WHERE j.id=$1 AND j.id=s.id AND j.steps=$2
                 AND j.state='waiting' AND j.owner_request IS NOT NULL AND j.access_kind IS NULL RETURNING j.id",
        )
        .bind(job)
        .bind(step)
        .bind(receipt)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(ai_company_application::employee::EmployeeToolError::Conflict)?;
        sqlx::query("INSERT INTO audit_records(actor_type,actor_human_id,action,target_type,target_id,before,after)
            VALUES('human',$1,'assistance.answer','runtime_job',$2,$3,$4)")
            .bind(owner.into_uuid()).bind(job).bind(serde_json::json!({"step":step}))
            .bind(serde_json::json!({"completed":completed})).execute(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }

    async fn enqueue(&self, actor: EmploymentId, work: Work<'_>) -> StoreResult<Uuid> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (purpose, task) = work.scope();
        let mut opening_materials: &[Uuid] = &[];
        let (mut prompt, version) = match work {
            Work::Opening {
                summarize,
                source,
                topic,
                discussion,
                prior_jobs,
                materials,
            } => {
                if !crate::material::can_share(&mut tx, None, materials).await? {
                    return Err(StoreError::Constraint("invalid meeting materials".into()));
                }
                // Serialize the first turn against assigning a new preparation round.
                sqlx::query("SELECT id FROM projects WHERE id=$1 FOR SHARE")
                    .bind(source)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
                opening_materials = materials;
                let project_reports:Option<serde_json::Value>=sqlx::query_scalar("SELECT coalesce((
                    SELECT jsonb_agg(jsonb_build_object('id',m.employee,'name',a.name,'position',pos.title) ORDER BY m.employee)
                    FROM active_project_members m JOIN employments e ON e.id=m.employee
                    JOIN agents a ON e.agent_id=a.id JOIN positions pos ON pos.id=e.position_id
                    WHERE m.project_id=p.id AND m.reports_to=$2 AND m.support_until IS NULL),'[]')
                    FROM projects p WHERE p.id=$1")
                    .bind(source).bind(actor.into_uuid()).fetch_optional(&mut *tx).await.map_err(db_error)?;
                let roster = match project_reports {
                    Some(list) => list,
                    None => reports(&mut tx, actor, None).await?,
                };
                (
                    serde_json::json!({"opening":source,"summarize":summarize,"topic":topic,"prior":discussion,"prior_jobs":prior_jobs,
                    "direct_reports":roster}),
                    None,
                )
            }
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
                if matches!(work, Work::Kickoff(_)) {
                    data = serde_json::json!({"objective":objective,"deliverables":brief.as_ref().map(|b| &b.outputs)});
                    data["summarize"] = (is_assignee == Some(true)).into();
                    if is_assignee == Some(true) {
                        data["direct_reports"] = reports(&mut tx, actor, Some(id)).await?;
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
                                 WHERE e.task_id=$1 AND e.version=$2 AND e.action IN ('return','iterate')",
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
                        data["direct_reports"] = reports(&mut tx,actor,Some(id)).await?;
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
                        data["direct_reports"]=reports(&mut tx,actor,Some(id)).await?;
                        data["deliveries"]=sqlx::query_scalar("SELECT COALESCE(jsonb_agg(jsonb_build_object('task_id',id,'objective',objective,
                            'version',version,'source',brief->'source','affected',ARRAY(SELECT impacted_tasks(id)),
                            'delivery',delivery,'outputs',(SELECT outputs FROM latest_submission s WHERE s.task_id=tasks.id)) ORDER BY id),'[]')
                            FROM tasks WHERE parent_id=$1 AND state='completed'")
                            .bind(id).fetch_one(&mut *tx).await.map_err(db_error)?;
                    }
                    _ => {}
                }
                if matches!(work, Work::Execute(_) | Work::Integrate(_)) {
                    let values = crate::input_delivery::fixed_inputs(&mut tx, id, purpose)
                        .await?
                        .ok_or(StoreError::StaleVersion)?;
                    if values != serde_json::json!({}) {
                        if let Some(serde_json::Value::String(text)) = data.get_mut("work_prompt") {
                            text.push_str(&format!("\n\n任务指定输入：{values}"));
                            data["resolved_inputs"] = values;
                        } else {
                            data["inputs"] = values;
                        }
                    }
                }
                if matches!(work, Work::Review(_)) {
                    let outputs: Option<serde_json::Value> = sqlx::query_scalar(
                        "SELECT jsonb_build_object('outputs',s.outputs||s.snapshots,
                         'verification',submission_checks(s.task_id,s.version)) FROM latest_submission l JOIN task_submissions s
                         ON s.task_id=l.task_id AND s.version=l.version WHERE l.task_id=$1",
                    )
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?;
                    if let Some(o) = outputs {
                        data["outputs"] = o["outputs"].clone();
                        if o["verification"].as_array().is_some_and(|r| !r.is_empty()) {
                            data["verification"] = o["verification"].clone();
                        }
                    }
                }
                (data, Some(version))
            }
        };
        if matches!(work, Work::Opening { .. } | Work::Kickoff(_)) && prompt["summarize"] == true {
            prompt["planning_summary_scope"] =
                serde_json::json!(["目标", "职责", "依赖", "交付接口", "既有约束", "待确认事项"]);
        }
        let id:Uuid=sqlx::query_scalar("INSERT INTO runtime_jobs(employment_id,prompt,meeting_turn,purpose,task_id,task_version)
            VALUES($1,$2,$3,$4,$5,$6) RETURNING id")
            .bind(actor.into_uuid()).bind(prompt.to_string()).bind(task.is_none()).bind(purpose)
            .bind(task.map(|id|id.into_uuid())).bind(version).fetch_one(&mut *tx).await.map_err(db_error)?;
        crate::material::share(&mut tx, None, Some(id), opening_materials).await?;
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
        let work: Option<Uuid> = sqlx::query_scalar("SELECT task_id FROM runtime_jobs WHERE id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .flatten();
        let roster = reports(&mut tx, actor, work).await?;
        sqlx::query(
            "UPDATE runtime_jobs j SET state='ready',
            prompt=CASE WHEN j.purpose='plan' THEN jsonb_set(j.prompt::jsonb,'{direct_reports}',$3)::text ELSE j.prompt END,
            updated_at=now(),queue_position=DEFAULT FROM scoped_runtime_jobs s
            WHERE j.id=$1 AND j.employment_id=$2 AND s.id=j.id
            AND j.state IN ('waiting','failed') AND j.owner_request IS NULL AND j.recovery_attempt IS NULL
                AND NOT CASE WHEN j.purpose='plan' THEN j.prompt::jsonb ? 'waiting_invitation' ELSE false END
                AND NOT EXISTS(SELECT FROM employee_plans a WHERE a.support_origin=j.id AND a.support_step=j.steps AND a.closed_at IS NULL)
                AND NOT EXISTS(
                SELECT FROM project_dialogues d WHERE d.origin=j.id AND d.blocking AND d.closed_at IS NULL)
            RETURNING j.id",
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
            "SELECT agent_id FROM handoff_ready_jobs j
            WHERE j.id IN (SELECT id FROM eligible_workers($1))
            GROUP BY j.agent_id ORDER BY min(j.queue_position)",
        )
        .bind(self.occupied())
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        Ok(rows.into_iter().map(AgentId::from_uuid).collect())
    }

    async fn next_job(&self, agent: AgentId) -> StoreResult<Option<Job>> {
        self.select_job(agent, false).await
    }

    async fn tool_session(&self, job: &Job) -> StoreResult<Option<Vec<u8>>> {
        if job.is_knowledge() {
            return Ok(None);
        }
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
            AND j.state IN ('waiting','failed') AND j.owner_request IS NULL AND j.recovery_attempt IS NULL
                AND NOT EXISTS(SELECT FROM employee_plans a WHERE a.support_origin=j.id AND a.support_step=j.steps AND a.closed_at IS NULL)
                AND NOT EXISTS(
                SELECT FROM project_dialogues d WHERE d.origin=j.id AND d.blocking AND d.closed_at IS NULL)
            RETURNING j.id")
            .bind(id).bind(actor.into_uuid()).fetch_optional(self.pool()).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
        Ok(())
    }

    async fn pause(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()> {
        sqlx::query("WITH paused AS (
            UPDATE runtime_jobs j SET state='waiting',steps=j.steps+1,updated_at=now()
            FROM scoped_runtime_jobs s WHERE j.id=s.id AND j.employment_id=$1 AND j.id=$2 AND j.purpose='execute' AND j.state='ready'
            RETURNING j.id,j.steps,j.purpose,j.updated_at)
            INSERT INTO work_attempts(job_id,step,scope,finished_at,action,outcome,job_state)
            SELECT id,steps,purpose,updated_at,'pause','wait','waiting' FROM paused RETURNING job_id")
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
        self.checkpoint_with_preview(job, step, session, None).await
    }
}

impl Database {
    /// The harness can supply only the exact named output files captured
    /// with this checkpoint. Their visibility never implies a submission.
    pub async fn checkpoint_with_preview(
        &self,
        job: &Job,
        step: &Step,
        session: Option<&[u8]>,
        preview: Option<&ai_company_application::delivery::Outputs>,
    ) -> StoreResult<()> {
        // Direct employee decisions can run a study tool during checkpointing.
        if self.attempt.is_none() && job.study().is_some() && step.outcome == Outcome::Coordinate {
            let tracked = self.start_attempt(job).await?;
            let result = tracked
                .checkpoint_attempt(job, step, session, preview, None)
                .await;
            if result.is_err() {
                tracked.abandon_attempt("checkpoint_error").await?;
            }
            return result;
        }
        self.checkpoint_attempt(job, step, session, preview, None)
            .await
    }

    pub async fn checkpoint_attempt(
        &self,
        job: &Job,
        step: &Step,
        session: Option<&[u8]>,
        preview: Option<&ai_company_application::delivery::Outputs>,
        failure: Option<&'static str>,
    ) -> StoreResult<()> {
        use ai_company_application::knowledge::Reading;
        let reading = if step.outcome == Outcome::Coordinate {
            Reading::parse(&step.progress)
        } else {
            None
        };
        // Do not hold the job or agenda locks across embedding requests.
        let vector = match &reading {
            Some(Reading::Knowledge { request, .. }) if job.is_knowledge() => {
                self.semantic_query(job.employment, Some(job), request)
                    .await?
            }
            _ => None,
        };
        let observation = match &reading {
            Some(Reading::Study {
                request, parent, ..
            }) => Some(crate::knowledge::study::observe(self, job, request, *parent).await?),
            _ => None,
        };
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let mut preparation = None;
        if job.purpose == "agenda" {
            let (plan,private):(Uuid,bool)=sqlx::query_as("SELECT id,premeeting FROM employee_plans WHERE job_id=$1 AND employment_id=$2 AND closed_at IS NULL FOR UPDATE")
                .bind(job.id).bind(job.employment.into_uuid()).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
            if private {
                preparation = Some(plan);
            }
        }
        if job.is_knowledge() || reading.is_some() {
            crate::knowledge::checkpoint(
                self,
                &mut tx,
                job,
                step,
                reading,
                crate::knowledge::Prepared {
                    vector,
                    observation,
                },
                session,
            )
            .await?;
            self.record_step(&mut tx, job, step, failure).await?;
            return tx.commit().await.map_err(db_error);
        }
        let mut progress = step.progress.as_str();
        let mut review_context = None;
        let state = match step.outcome {
            Outcome::FollowUp => {
                crate::agenda::follow_up(&mut tx, job.id, &step.progress).await?;
                "done"
            }
            Outcome::Coordinate => "waiting",
            Outcome::Done | Outcome::Wait if job.purpose == "plan" => {
                use sqlx::Acquire;
                let mut batch = tx.begin().await.map_err(db_error)?;
                match delegate(&mut batch, job, step).await {
                    Ok(state) => {
                        batch.commit().await.map_err(db_error)?;
                        state
                    }
                    Err(StoreError::Constraint(reason))
                        if reason == crate::input_transfer::INVALID_TRANSFER =>
                    {
                        batch.rollback().await.map_err(db_error)?;
                        progress = "分工方案未通过校验。未创建子任务。请核对转交的输入名称与时机，整包委派保留已有开工条件。";
                        if job.progress == progress {
                            "failed"
                        } else {
                            "ready"
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            Outcome::Done if matches!(job.purpose.as_str(), "execute" | "review") => {
                let reply =
                    serde_json::from_str::<serde_json::Value>(&step.progress).unwrap_or_default();
                if job.purpose == "review"
                    && reply["action"] == "approve"
                    && reply.get("reuse").is_some()
                {
                    let mut assignment: serde_json::Value =
                        serde_json::from_str(&job.prompt).map_err(|_| StoreError::StaleVersion)?;
                    review_context = assignment.get_mut("reuse").map(serde_json::Value::take);
                }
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
            "UPDATE runtime_jobs j SET state=$4,progress=$5,steps=j.steps+1,queue_position=DEFAULT,team_lookup=NULL,knowledge_takeaway=NULL,
            input_tokens=j.input_tokens+$6,output_tokens=j.output_tokens+$7,updated_at=now(),tool_session=COALESCE($8,j.tool_session),
            reviewed_conditions=$9,handoff_draft=NULL,handoff_waiting=false,handoff_versions=$10,
            recovery_note=CASE WHEN $4='failed' THEN j.recovery_note END
            FROM scoped_runtime_jobs s WHERE s.id=j.id
            AND NOT EXISTS(SELECT FROM knowledge_sessions k WHERE k.job_id=j.id)
            AND j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready' RETURNING j.id",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .bind(state)
        .bind(progress)
        .bind(step.input_tokens)
        .bind(step.output_tokens)
        .bind(session)
        // Record what this employee actually saw, even if inputs changed mid-turn.
        .bind(review_context.as_ref().or_else(|| job.coordination.as_ref()
            .filter(|_| step.outcome==Outcome::Wait && matches!(job.purpose.as_str(),"unblock"|"integrate"))
            .map(|c| &c["project"]["conditions"]).filter(|v| v.is_object())))
        .bind(job.coordination.as_ref()
            .and_then(|c| c["handoff"]["versions"].as_object().map(|_| &c["handoff"]["versions"])))
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        if state == "done" && matches!(job.purpose.as_str(), "execute" | "integrate") {
            crate::input_delivery::reconcile(&mut *tx, Some(job.id)).await?;
        }
        if let Some(plan) = preparation {
            crate::preparation::record(&mut tx, plan, job, step).await?;
        } else if step.outcome == Outcome::Coordinate {
            crate::dialogue::coordinate(self, &mut tx, job, &step.progress).await?;
        } else if job.purpose == "agenda" && step.outcome == Outcome::Done {
            crate::agenda::finish(&mut tx, job, &step.progress).await?;
            sqlx::query("UPDATE employee_plans SET response=$2,note=NULL WHERE job_id=$1 AND consultation IS NOT NULL")
                .bind(job.id).bind(&step.progress).execute(&mut *tx).await.map_err(db_error)?;
        } else if job.purpose == "meeting" {
            crate::meeting::finish_turn(&mut tx, job.id).await?;
            crate::preparation::after_meeting(&mut tx, job.id).await?;
        } else if job.purpose == "kickoff" && step.outcome == Outcome::Done {
            crate::meeting::finish_kickoff(&mut tx, job.id).await?;
        }
        if step.outcome == Outcome::Continue {
            if let Some(outputs) = preview.filter(|outputs| !outputs.is_empty()) {
                use sqlx::Acquire;
                let mut capture = tx.begin().await.map_err(db_error)?;
                match crate::inspection::checkpoint(self, &mut capture, job, outputs).await {
                    Ok(()) => capture.commit().await.map_err(db_error)?,
                    // A missing preview must not cost the employee their work.
                    Err(StoreError::StaleVersion | StoreError::Constraint(_)) => {
                        capture.rollback().await.map_err(db_error)?
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        self.record_step(&mut tx, job, step, failure).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }

    pub async fn automatic_job(&self, agent: AgentId) -> StoreResult<Option<Job>> {
        self.select_job(agent, true).await
    }
    async fn select_job(&self, agent: AgentId, automatic: bool) -> StoreResult<Option<Job>> {
        let row=sqlx::query("SELECT j.*,a.name,p.title,h.handbook,saved.study_steps,saved.recovery_note,
            live.contents AS handoff_contents,live.versions AS handoff_versions,saved.handoff_draft,
            CASE WHEN j.purpose='execute' THEN (
                SELECT jsonb_object_agg(r.input_name,r.value)
                FROM resolved_inputs r JOIN tasks target ON target.id=r.target
                WHERE r.target=j.task_id AND target.assignee=j.employment_id
                  AND target.version=j.task_version AND target.state='working'
                  AND r.required_at='integrate' AND r.kind<>'integer' AND r.value IS NOT NULL
                  AND NOT EXISTS(SELECT FROM tasks child WHERE child.parent_id=target.id)
            ) END AS leaf_inputs,
            (SELECT jsonb_build_object('origin',s.origin,'department_id',s.department_id,
                'pending',ARRAY(SELECT role_title FROM hiring_requests h
                    WHERE h.requester_employment_id=e.id AND h.requesting_department_id=s.department_id
                    AND h.status='pending' AND h.related_task_id IS NULL ORDER BY h.created_at))
             FROM recruitment_scope s WHERE s.job=j.id) AS recruitment,
            CASE WHEN k.job_id IS NOT NULL THEN jsonb_build_object('question',k.question)::text
            WHEN j.purpose IN ('meeting','kickoff') AND j.assignment IS JSON OBJECT THEN
                (j.assignment::jsonb || jsonb_build_object('my_profile',wp.profile)
                 || coalesce((SELECT jsonb_build_object('private_preparation',jsonb_build_object(
                        'topic',prep.title,'note',prep.note,'ready',prep.outcome IS NOT DISTINCT FROM 'done'))
                     FROM employee_plans prep JOIN projects project ON project.id=prep.consultation
                     WHERE prep.premeeting AND prep.employment_id=e.id AND project.archived_at IS NULL
                       AND prep.consultation::text=j.assignment::jsonb->>'opening'
                       AND (prep.closed_at IS NULL OR prep.outcome='done')
                       AND NOT EXISTS (SELECT FROM opening_turns prev WHERE prev.project=prep.consultation::text
                           AND prev.state='done' AND (prev.chair OR prev.employment_id=e.id))
                     ),'{}'::jsonb))::text
            WHEN j.purpose IN ('plan','integrate') AND EXISTS (SELECT FROM tasks WHERE id=j.task_id AND (project_id IS NOT NULL OR autonomous))
            THEN (j.assignment::jsonb || jsonb_build_object('direct_reports',coalesce((
              SELECT jsonb_agg(jsonb_build_object('id',r.id,'name',n.name,'position',pos.title,
                'department',dept.name,'scope',CASE WHEN r.department_id=e.department_id THEN 'team' ELSE 'department' END) ORDER BY r.id)
              FROM employments r JOIN agents n ON n.id=r.agent_id JOIN positions pos ON pos.id=r.position_id
              JOIN departments dept ON dept.id=r.department_id
              WHERE r.id IN (SELECT task_recipients(j.task_id,j.employment_id))),'[]'))
              -- The event note is an audit transcript. Replace even previously queued
              -- minutes with the final chair turn from this exact kickoff, or null.
              || CASE WHEN j.purpose='plan' THEN jsonb_build_object('minutes',(
                SELECT CASE WHEN chair.prompt::jsonb ? 'planning_summary_scope' THEN chair.progress END
                FROM (SELECT version,occurred_at,snapshot FROM task_events
                      WHERE task_id=j.task_id AND action='kickoff_minutes' AND actor_employment=j.employment_id
                      ORDER BY version DESC LIMIT 1) ev
                JOIN runtime_jobs chair ON chair.employment_id=j.employment_id AND chair.state='done'
                    AND chair.updated_at<=ev.occurred_at
                WHERE (chair.purpose='kickoff' AND chair.task_id=j.task_id AND chair.task_version=ev.version-1)
                   OR (ev.version=3 AND ev.snapshot->>'parent_id' IS NULL AND EXISTS(
                       SELECT FROM opening_turns o WHERE o.id=chair.id AND o.chair
                           AND o.project=ev.snapshot#>>'{brief,source,id}'))
                ORDER BY chair.updated_at DESC,chair.id DESC LIMIT 1
              )) ELSE '{}'::jsonb END)::text
            WHEN j.purpose='agenda' AND EXISTS(SELECT FROM pending_project_invitations WHERE job_id=j.id)
            THEN (SELECT jsonb_build_object('source','project_invitation','invitation',to_jsonb(i)-'job_id')::text
                FROM pending_project_invitations i WHERE i.job_id=j.id)
            WHEN j.purpose='agenda' THEN (
                SELECT (j.assignment::jsonb || jsonb_build_object('now',now(),'task_id',ap.task_id,
                  'team_work',CASE WHEN ap.task_id IS NULL AND ap.consultation IS NULL THEN
                      (SELECT coalesce(jsonb_agg(jsonb_build_object('parent',t.parent_id,'objective',t.objective,
                        'state',t.state,'assignee',t.assignee) ORDER BY t.id),'[]') FROM tasks t
                        JOIN tasks parent ON t.parent_id=parent.id
                        WHERE parent.assignee=j.employment_id AND parent.state IN ('working','blocked'))
                     ELSE '[]'::jsonb END,
                  'support_tools',ap.support_tools,'support_until',ap.support_until,
                  'requested_by',(SELECT employment_id FROM runtime_jobs WHERE id=ap.support_origin),
                  'source',CASE WHEN ap.premeeting THEN 'research' WHEN ap.support_origin IS NOT NULL THEN 'support' WHEN ap.consultation IS NOT NULL THEN 'consultation' WHEN w.position_id IS NOT NULL THEN 'duty' WHEN w.agent_id IS NOT NULL THEN 'initiative' ELSE 'personal' END,
                  'allow_sharing',ap.allow_sharing,
                  'previous_note',(SELECT left(prev.note,2000) FROM employee_plans prev
                     WHERE prev.consultation IS NULL AND ap.consultation IS NULL AND prev.employment_id=ap.employment_id AND prev.task_id IS NOT DISTINCT FROM ap.task_id AND prev.pattern_id IS NOT DISTINCT FROM ap.pattern_id
                     AND prev.outcome='done' AND prev.closed_at<=ap.ready_at AND prev.note IS NOT NULL
                     ORDER BY prev.closed_at DESC LIMIT 1),
                  'trigger_message',(SELECT jsonb_build_object('from',m.sender_id,'body',m.body) FROM employee_messages m
                    WHERE m.id=ap.message_id AND m.recipient_id=j.employment_id),
                  'work',coalesce((SELECT jsonb_agg(jsonb_build_object('task_id',t.id,'objective',t.objective,
                        'state',t.state,'version',t.version,'assignee',t.assignee) ORDER BY t.id)
                    FROM tasks t WHERE (ap.consultation IS NULL AND ap.task_id IS NULL AND t.assignee=j.employment_id AND t.state IN ('working','blocked'))
                       OR (ap.task_id IS NOT NULL AND (t.id=ap.task_id OR t.parent_id=ap.task_id))),'[]')
                ) || CASE WHEN ap.premeeting THEN jsonb_build_object('research',
                    (SELECT context FROM preparation_context WHERE id=ap.id)) ELSE '{}'::jsonb END
                )::text FROM employee_plans ap LEFT JOIN work_patterns w ON w.id=ap.pattern_id WHERE ap.job_id=j.id AND ap.employment_id=j.employment_id
            ) ELSE j.assignment END AS work_context,
            CASE WHEN st.id IS NOT NULL THEN jsonb_build_object('knowledge',st.result,
                'study',jsonb_build_object('id',st.id,'version',st.version))
            WHEN k.job_id IS NOT NULL THEN jsonb_build_object('knowledge',k.result)
            WHEN j.purpose='agenda' OR (j.purpose IN ('plan','execute','review','integrate','unblock')
                AND EXISTS(SELECT FROM tasks WHERE id=j.task_id AND autonomous))
            THEN jsonb_build_object(
              'my_profile',wp.profile,
              'knowledge_takeaway',saved.knowledge_takeaway,
              'project',(SELECT jsonb_build_object('id',s.project_id,'name',project.name,'lead',project.lead,
                 'policy',(SELECT to_jsonb(pol)-'project_id' FROM project_policies pol WHERE pol.project_id=s.project_id),
                 'conditions',CASE WHEN j.purpose IN ('unblock','integrate') THEN task_review_conditions(j.task_id,$4) END,
                 'can_invite',s.support_until IS NULL,
                 'workspace',(SELECT to_jsonb(f)-'employee'-'project_id' FROM employee_folders f
                    WHERE f.project_id=s.project_id AND f.employee=s.employee),
                 'issues',coalesce((SELECT jsonb_agg(jsonb_build_object('id',i.id,'task',i.task_id,'description',i.description))
                     FROM project_issues i JOIN tasks target ON target.id=i.task_id LEFT JOIN tasks parent ON parent.id=target.parent_id
                     WHERE i.project_id=s.project_id AND i.resolved_at IS NULL AND s.employee IN (target.assignee,parent.assignee,i.reporter)),'[]'),
                 'base_stage',(SELECT jsonb_build_object('id',t.base_stage,'version',a.version,'sha256',a.sha256)
                     FROM tasks t JOIN latest_submission a ON t.base_stage=a.task_id WHERE t.id=j.task_id AND t.assignee=s.employee),
                 'change_reason',(SELECT e.note FROM task_events e WHERE e.task_id=j.task_id AND e.action='requirement_changed'
                     ORDER BY e.version DESC LIMIT 1),
                 'members',ARRAY(SELECT m.employee FROM active_project_members m
                    WHERE m.project_id=s.project_id AND m.department_id=e.department_id),
                 'library',coalesce((SELECT jsonb_agg(to_jsonb(f)) FROM (
                      SELECT d.material_id,d.title,d.category,d.revision,d.document,
                       d.publisher IS DISTINCT FROM s.employee AND NOT EXISTS(SELECT FROM project_receipts a
                         WHERE a.project_id=d.project_id AND a.employee=s.employee AND a.material_id=d.material_id) unread
                      FROM project_library d JOIN project_readers r USING(project_id,material_id)
                      WHERE r.project_id=s.project_id AND r.employee=s.employee
                      ORDER BY d.created_at DESC LIMIT 40) f),'[]'))
                  || CASE WHEN project.lead=s.employee AND s.support_until IS NULL AND j.task_id IS NOT NULL
                     THEN COALESCE((
                       SELECT jsonb_build_object('goal',jsonb_build_object(
                           'stage',root.id,'revision',root.brief->'source'->'version',
                           'objective',left(root.objective,240),'criteria',left(root.criteria,240),
                           'change_reason',(SELECT left(ev.note,240) FROM task_events ev
                               WHERE ev.task_id=root.id AND ev.action='requirement_changed'
                               ORDER BY ev.version DESC LIMIT 1)))
                       FROM tasks assigned JOIN tasks root ON root.id=CASE
                           WHEN j.purpose IN ('review','unblock') THEN assigned.parent_id ELSE assigned.id END
                       WHERE assigned.id=j.task_id AND root.project_id=s.project_id
                         AND root.parent_id IS NULL AND root.assignee=s.employee
                     ),'{}'::jsonb) ELSE '{}'::jsonb END
                  FROM project_job_scope s JOIN projects project ON project.id=s.project_id WHERE s.job_id=j.id),
              'shareable_materials',coalesce((SELECT jsonb_agg(to_jsonb(f)) FROM
                  (SELECT id,name,kind FROM meeting_materials WHERE author=j.employment_id ORDER BY created_at DESC LIMIT 20) f),'[]'),
              'colleagues',coalesce((SELECT jsonb_agg(jsonb_build_object('id',c.id,'name',person.name,
                    'position',role.title,'department',dept.name,'same_department',c.department_id=e.department_id) ORDER BY c.id)
                FROM employments c JOIN agents person ON person.id=c.agent_id JOIN positions role ON role.id=c.position_id
                JOIN departments dept ON dept.id=c.department_id WHERE c.status='active' AND c.id<>j.employment_id),'[]'),
              'support',coalesce((SELECT jsonb_agg(to_jsonb(replies)) FROM (
                  SELECT p.title,p.employment_id AS employee,p.outcome,p.response
                  FROM employee_plans p WHERE p.support_origin=j.id AND p.closed_at IS NOT NULL
                  ORDER BY p.support_step DESC,p.id LIMIT 40) replies),'[]'),
              'pending_plans',coalesce((SELECT jsonb_agg(jsonb_build_object('id',pending.id,
                  'title',pending.title,'due_at',pending.due_at,'wake_on',pending.wake_on) ORDER BY pending.created_at)
                FROM employee_plans pending WHERE pending.consultation IS NULL AND pending.employment_id=j.employment_id
                   AND pending.closed_at IS NULL AND pending.ready_at IS NULL AND pending.automatic AND pending.pattern_id IS NULL AND NOT pending.input_reminder AND pending.inspection_snapshot IS NULL
                  AND NOT EXISTS(SELECT FROM project_members m WHERE m.invitation=pending.id)
                  AND pending.task_id IS NOT DISTINCT FROM CASE WHEN j.purpose IN ('review','unblock')
                      THEN (SELECT parent_id FROM tasks WHERE id=j.task_id) ELSE j.task_id END),'[]'),
              'decisions',coalesce((SELECT jsonb_agg(note ORDER BY closed_at) FROM (
                SELECT d.closed_at,jsonb_build_object('meeting_id',m.id,'topic',m.topic,'conclusion',d.conclusion) note
                FROM project_tasks current_task JOIN project_tasks related USING(root_id)
                JOIN project_dialogues d ON d.scope_task=related.task_id JOIN meetings m ON m.id=d.id
                WHERE current_task.task_id=j.task_id AND d.closed_at IS NOT NULL AND NOT m.cancelled
                    AND j.employment_id=ANY(m.accepted) AND d.has_minutes
                ORDER BY d.closed_at DESC LIMIT 8) recent),'[]')
            ) END AS coordination
            FROM handoff_ready_jobs j JOIN employments e ON e.id=j.employment_id
            JOIN runtime_jobs saved ON saved.id=j.id
            LEFT JOIN knowledge_sessions k ON k.job_id=j.id
            LEFT JOIN employee_studies st ON st.id=k.study_id AND st.agent_id=e.agent_id
            LEFT JOIN live_handoffs live ON live.target=j.task_id AND j.purpose IN ('execute','integrate')
            JOIN employee_professional_profiles wp ON wp.employment_id=e.id
            LEFT JOIN current_handbooks h ON h.employment_id=e.id
            JOIN agents a ON a.id=e.agent_id JOIN positions p ON p.id=e.position_id
            WHERE e.agent_id=$1 AND e.status='active'
            AND (NOT $2 OR j.id IN (SELECT id FROM eligible_workers($3)))
            ORDER BY (j.purpose IN ('kickoff','meeting')) DESC,
                EXISTS(SELECT FROM employee_plans a JOIN work_patterns w ON w.id=a.pattern_id
                    WHERE a.job_id=j.id AND w.agent_id IS NOT NULL),j.queue_position LIMIT 1")
            .bind(agent.into_uuid()).bind(automatic).bind(self.occupied()).bind(std::env::var("AI_COMPANY_EXECUTION_EPOCH").ok()).fetch_optional(self.pool()).await.map_err(db_error)?;
        let Some(r) = row else { return Ok(None) };
        let mut job = Job {
            images: vec![],
            id: r.get("id"),
            employment: EmploymentId::from_uuid(r.get("employment_id")),
            name: r.get("name"),
            position: r.get("title"),
            prompt: r.get("work_context"),
            coordination: r.get("coordination"),
            progress: r.get("progress"),
            purpose: r.get("purpose"),
            steps: r.get("steps"),
        };
        if let Some(note) = r.get::<Option<String>, _>("recovery_note") {
            let receipt = format!("所有者已核实上一次工具操作，请勿重复已完成的操作。{note}");
            if let Some(data) = &mut job.coordination {
                data["recovery"] = serde_json::Value::String(receipt);
            } else {
                job.progress.push_str(&format!("\n{receipt}"));
            }
        }
        if let Some(data) = &mut job.coordination {
            let remaining = (self.study_limit - r.get::<i32, _>("study_steps")).max(0);
            if let Some(study) = data.get_mut("study") {
                study["remaining"] = serde_json::json!(remaining);
                study["web"] =
                    serde_json::json!(self.study_tools.as_ref().is_some_and(|t| t.web_enabled()));
                study["commands"] = serde_json::json!(self
                    .study_tools
                    .as_ref()
                    .is_some_and(|t| t.commands_enabled()));
            } else if remaining == 0 && !data["knowledge"].is_object() {
                data["study_exhausted"] = serde_json::json!(true);
            }
        }
        if job.is_knowledge() {
            job.progress.clear();
            return Ok(Some(job));
        }
        if matches!(job.purpose.as_str(), "execute" | "review" | "integrate")
            && job
                .coordination
                .as_ref()
                .is_some_and(|c| c["project"].is_object())
        {
            let accepted = crate::input_reminders::accepted_inputs(self.pool(), &job).await?;
            if let Some(data) = job.coordination.as_mut().filter(|_| !accepted.is_empty()) {
                data["accepted_inputs"] = accepted.into();
            }
        }
        let mut prompt = job.prompt;
        // Several reviews may be queued together. Only the reviewer actually
        // picking up the last one can see all previously accepted submissions.
        if job.purpose == "review" {
            if let Some(candidate) =
                crate::reuse::candidate(self.pool(), r.get("task_id"), job.employment).await?
            {
                let mut data: serde_json::Value =
                    serde_json::from_str(&prompt).map_err(|_| StoreError::StaleVersion)?;
                data["reuse"] = candidate.context;
                prompt = data.to_string();
            }
        }
        if let Some(accepted) = r.get::<Option<serde_json::Value>, _>("leaf_inputs") {
            let mut data: serde_json::Value =
                serde_json::from_str(&prompt).map_err(|_| StoreError::StaleVersion)?;
            if let Some(serde_json::Value::String(text)) = data.get_mut("work_prompt") {
                text.push_str(&format!(
                    "\n本任务自行整合，指定的整合输入可直接使用：{accepted}"
                ));
            }
            let map = data.as_object_mut().ok_or(StoreError::StaleVersion)?;
            let inputs = map
                .entry("resolved_inputs")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .ok_or(StoreError::StaleVersion)?;
            inputs.extend(
                accepted
                    .as_object()
                    .ok_or(StoreError::StaleVersion)?
                    .clone(),
            );
            prompt = data.to_string();
        }
        if let Some(scope) = r.get::<Option<serde_json::Value>, _>("recruitment") {
            let mut data: serde_json::Value =
                serde_json::from_str(&prompt).map_err(|_| StoreError::StaleVersion)?;
            data["recruitment"] = scope;
            prompt = data.to_string();
        }
        job.prompt = ContextBuilder::with_handbook(prompt, r.get("handbook"));
        if let Some(team) = crate::team_memory::context(self, &job).await? {
            job.attach_team(team);
        }
        if let Some(inspection) = crate::inspection::context(self, &job).await? {
            if let Some(data) = job.coordination.as_mut() {
                data["inspection"] = inspection;
            }
        }
        if let Some(handoff) = crate::input_reminders::context(self, &job).await? {
            if let Some(data) = job.coordination.as_mut() {
                data["handoff"] = handoff;
            }
        }
        crate::input_delivery::attach(
            &mut job,
            r.get("handoff_versions"),
            r.get("handoff_contents"),
            r.get("handoff_draft"),
        )?;
        if matches!(job.purpose.as_str(), "meeting" | "kickoff" | "agenda")
            || job.prompt.contains("project_material")
            || job
                .coordination
                .as_ref()
                .is_some_and(|v| v["project"].is_object())
        {
            job.images = self
                .material_context(job.id, job.employment, job.steps, &mut job.prompt)
                .await?;
        }
        self.attach_memory_index(&mut job).await?;
        Ok(Some(job))
    }
}
