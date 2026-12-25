//! Project discussions run between work checkpoints. The initiating task retains
//! its version, session and access rules until a separate authorized transition.
use crate::{
    meeting::{free_slot, notify},
    repository::db_error,
};
use ai_company_application::{
    action::Coordination,
    ports::{StoreError, StoreResult},
    runtime::Job,
};
use ai_company_domain::task::Participant;
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;
type Tx<'a> = Transaction<'a, Postgres>;

async fn resume(tx: &mut Tx<'_>, id: Uuid, note: &str) -> StoreResult<()> {
    sqlx::query("UPDATE runtime_jobs SET state='ready',progress=$2,updated_at=now(),queue_position=DEFAULT WHERE id=$1")
        .bind(id).bind(note).execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

async fn send_support(
    tx: &mut Tx<'_>,
    job: &Job,
    recipients: &[Uuid],
    topic: &str,
    materials: &[Uuid],
    minutes: u32,
    progress: &str,
) -> StoreResult<()> {
    if !crate::support::request(tx, job, recipients, topic, materials, minutes).await? {
        return resume(
            tx,
            job.id,
            &format!("{progress}\n请求未发出，请检查在职人员和附件共享权限。"),
        )
        .await;
    }
    sqlx::query("UPDATE runtime_jobs SET progress=$2 WHERE id=$1")
        .bind(job.id)
        .bind(progress)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

struct Booking {
    origin: Uuid,
    scope: Option<Uuid>,
    host: Uuid,
    guests: Vec<Uuid>,
    topic: String,
    delay: u16,
    materials: Vec<Uuid>,
}

impl Booking {
    async fn reserve(mut self, tx: &mut Tx<'_>) -> StoreResult<Option<chrono::DateTime<Utc>>> {
        if !crate::material::can_discuss(tx, Some(self.host), &self.materials, Some(self.origin))
            .await?
        {
            return Ok(None);
        }
        self.guests.push(self.host);
        let duration = Duration::minutes(15);
        let earliest = Utc::now() + Duration::minutes(self.delay.into());
        let Some(start) = free_slot(tx, &self.guests, earliest, duration).await? else {
            return Ok(None);
        };
        // Locking in free_slot serializes duplicate requests across scheduler workers.
        if self.delay > 0 {
            let existing = sqlx::query_scalar(
                "SELECT m.starts_at FROM meetings m JOIN project_dialogues d ON d.id=m.id
                WHERE d.scope_task IS NOT DISTINCT FROM $1 AND d.closed_at IS NULL AND NOT d.blocking AND NOT m.cancelled
                AND m.host=$2 AND m.topic=$3 AND m.participants @> $4 AND m.participants <@ $4
                AND ARRAY(SELECT material_id FROM material_shares WHERE meeting_id=m.id ORDER BY ordinal)=$5::uuid[]
                AND m.starts_at>now() ORDER BY m.starts_at LIMIT 1",
            )
            .bind(self.scope)
            .bind(self.host)
            .bind(&self.topic)
            .bind(&self.guests)
            .bind(&self.materials)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
            if existing.is_some() {
                return Ok(existing);
            }
        }
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO meetings(host,kind,topic,starts_at,ends_at,participants,accepted)
            VALUES($1,'ad_hoc',$2,$3,$4,$5,ARRAY[$1::uuid]) RETURNING id",
        )
        .bind(self.host)
        .bind(self.topic)
        .bind(start)
        .bind(start + duration)
        .bind(self.guests)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        sqlx::query(
            "INSERT INTO project_dialogues(id,origin,scope_task,blocking) VALUES($1,$2,$3,$4)",
        )
        .bind(id)
        .bind(self.origin)
        .bind(self.scope)
        .bind(self.delay == 0)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
        crate::material::share(tx, Some(id), None, &self.materials).await?;
        notify(tx, id).await?;
        Ok(Some(start))
    }
}

pub(super) async fn coordinate(
    db: &crate::Database,
    tx: &mut Tx<'_>,
    job: &Job,
    raw: &str,
) -> StoreResult<()> {
    let host = job.employment.into_uuid();
    let command = Coordination::parse(raw, &job.purpose, host);
    // Requests lock the parent first, then the requesting task, in the same
    // order as a manager forwarding an input while a request is in flight.
    let task: Option<Uuid> = if matches!(command, Some(Coordination::ForwardInputs { .. })) {
        // Never take the task ID from the message. Only the parent of this
        // authenticated work turn may delegate, including on a follow-up.
        sqlx::query_scalar(
            "SELECT task_id FROM input_reminder_scope
            WHERE id=$1 AND employment_id=$2 AND purpose=$3 AND steps=$4 AND state='waiting'",
        )
        .bind(job.id)
        .bind(host)
        .bind(&job.purpose)
        .bind(job.steps + 1)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
    } else if job.purpose == "meeting"
        || matches!(
            command,
            Some(
                Coordination::RequestInput { .. }
                    | Coordination::ShowProgress { .. }
                    | Coordination::RequestInspection { .. }
                    | Coordination::ListInspections { .. }
                    | Coordination::InspectWork { .. }
                    | Coordination::InspectionFeedback { .. }
            )
        )
    {
        None
    } else if job.purpose == "agenda" {
        sqlx::query_scalar("SELECT task_id FROM employee_plans WHERE job_id=$1 AND employment_id=$2 AND closed_at IS NULL FOR UPDATE")
            .bind(job.id).bind(host).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?
    } else {
        Some(
            sqlx::query_scalar(
                "SELECT CASE WHEN j.purpose IN ('review','unblock') THEN t.parent_id ELSE t.id END
        FROM tasks t JOIN runtime_jobs j ON j.task_id=t.id AND j.task_version=t.version
        WHERE j.id=$1 AND j.purpose=$2 AND t.autonomous FOR UPDATE OF t",
            )
            .bind(job.id)
            .bind(&job.purpose)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::StaleVersion)?,
        )
    };
    match command {
        Some(
            ref cmd @ (Coordination::ShowProgress { ref progress, .. }
            | Coordination::RequestInspection { ref progress, .. }
            | Coordination::ListInspections { ref progress, .. }
            | Coordination::InspectWork { ref progress, .. }
            | Coordination::InspectionFeedback { ref progress, .. }),
        ) => {
            use sqlx::Acquire;
            let mut save = tx.begin().await.map_err(db_error)?;
            let receipt = match crate::inspection::act(db, &mut save, job, cmd).await {
                Ok(receipt) => {
                    save.commit().await.map_err(db_error)?;
                    receipt
                }
                Err(StoreError::Constraint(_) | StoreError::StaleVersion) => {
                    save.rollback().await.map_err(db_error)?;
                    "阶段检查操作未生效，请核对当前任务、版本或可展示的成果。可继续原工作。"
                        .to_owned()
                }
                Err(error) => return Err(error),
            };
            resume(tx, job.id, &format!("{progress}\n{receipt}")).await
        }
        Some(Coordination::RequestInput { request, progress }) => {
            let receipt = match crate::input_reminders::request(tx, job, &request).await {
                Ok(()) => "已向直接派工人提出资料请求。可继续其他工作。",
                Err(StoreError::Constraint(_) | StoreError::StaleVersion) => {
                    "当前任务无法发起资料请求，请核对任务范围。"
                }
                Err(error) => return Err(error),
            };
            resume(tx, job.id, &format!("{progress}\n{receipt}")).await
        }
        Some(Coordination::ForwardInputs {
            task_id,
            inputs,
            progress,
        }) => {
            use sqlx::Acquire;
            let parent = task.ok_or(StoreError::StaleVersion)?;
            let mut save = tx.begin().await.map_err(db_error)?;
            let receipt =
                match crate::input_transfer::forward(&mut save, parent, host, task_id, &inputs)
                    .await
                {
                    Ok(()) => {
                        save.commit().await.map_err(db_error)?;
                        "已安排转交。资料通过验收后，接收人可在任务中取得。"
                    }
                    Err(StoreError::Constraint(_) | StoreError::StaleVersion) => {
                        save.rollback().await.map_err(db_error)?;
                        "未转交。请核对直属任务、现有输入及其名称，也可以继续其他工作。"
                    }
                    Err(error) => return Err(error),
                };
            resume(tx, job.id, &format!("{progress}\n{receipt}")).await
        }
        Some(Coordination::UpdateIntroduction {
            expected,
            introduction,
            progress,
        }) => {
            let result =
                crate::work_profile::set_introduction(tx, job.employment, expected, &introduction)
                    .await;
            let receipt = match result {
                Ok(_) => "已更新本人专业介绍。",
                Err(StoreError::StaleVersion) => {
                    "专业介绍未更新，请参考本人最新版本，或直接继续工作。"
                }
                Err(error) => return Err(error),
            };
            resume(tx, job.id, &format!("{progress}\n{receipt}")).await
        }
        Some(Coordination::RecallTeam {
            query,
            employee,
            offset,
            progress,
        }) => {
            // Results are rebuilt under current permissions for this employee only.
            let receipt = match crate::team_memory::lookup(tx, job, &query, employee, offset).await
            {
                Ok(()) => "查阅结果见本轮 team。",
                Err(StoreError::StaleVersion) => "无法查阅。请核对当前可派工范围，或直接继续工作。",
                Err(error) => return Err(error),
            };
            resume(tx, job.id, &format!("{progress}\n{receipt}")).await
        }
        Some(Coordination::RememberColleague {
            employee,
            expected,
            note,
            progress,
        }) => {
            let result = crate::team_memory::remember(tx, job, employee, expected, &note).await;
            let receipt = match result {
                Ok(()) => "已更新本人合作记忆。",
                Err(StoreError::StaleVersion) => {
                    "未写入。请核对当前可派工范围和记忆版本，或直接继续工作。"
                }
                Err(error) => return Err(error),
            };
            resume(tx, job.id, &format!("{progress}\n{receipt}")).await
        }
        Some(Coordination::RequestHire { role }) => {
            let note = crate::employee::request_staff(tx, job, &role).await?;
            // Never use the application or its receipt as a public speech.
            resume(tx, job.id, if job.purpose == "meeting" { "" } else { note }).await
        }
        Some(command @ (Coordination::AcceptProject | Coordination::DeclineProject)) => {
            let id=sqlx::query_scalar("SELECT project_id FROM pending_project_invitations WHERE job_id=$1 AND employee=$2")
                .bind(job.id).bind(host).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
            let op = if matches!(command, Coordination::AcceptProject) {
                ai_company_application::project::Change::Accept
            } else {
                ai_company_application::project::Change::Decline
            };
            crate::project::change(tx, Participant::Employee(job.employment), id, op)
                .await
                .map_err(|_| StoreError::StaleVersion)
        }
        Some(Coordination::InviteProject {
            employee,
            support_minutes,
            progress,
        }) => {
            let Some(pid)=sqlx::query_scalar("SELECT project_id FROM project_job_scope WHERE job_id=$1 AND employee=$2 AND support_until IS NULL")
                .bind(job.id).bind(host).fetch_optional(&mut **tx).await.map_err(db_error)? else{return Err(StoreError::StaleVersion)};
            let op = ai_company_application::project::Change::Invite {
                employee,
                support_minutes,
                reports_to: Some(host),
            };
            let note = match crate::project::change(
                tx,
                Participant::Employee(job.employment),
                pid,
                op,
            )
            .await
            {
                Ok(()) if job.purpose == "plan" && support_minutes.is_none() => {
                    // Keep this planning turn waiting for its own invitation. The
                    // employee gets to decide before the manager plans again.
                    sqlx::query("UPDATE runtime_jobs j SET
                            prompt=jsonb_set(j.prompt::jsonb,'{waiting_invitation}',to_jsonb(m.invitation))::text,
                            progress=$4
                            FROM project_members m WHERE j.id=$1 AND m.project_id=$2 AND m.employee=$3")
                            .bind(job.id).bind(pid).bind(employee)
                            .bind(format!("{progress}\n已发出入组邀请，等待本人答复。"))
                            .execute(&mut **tx).await.map_err(db_error)?;
                    return Ok(());
                }
                Ok(()) => "邀请已发送，接受后才加入项目。",
                Err(ai_company_application::employee::EmployeeToolError::Store(e)) => {
                    return Err(e)
                }
                Err(_) => "未发送，请检查是否同部门、在职或已入组。跨部门可请求协助。",
            };
            resume(tx, job.id, &format!("{progress}\\n{note}")).await
        }
        Some(Coordination::ReadProjectGoal { source, progress }) => {
            let goal = crate::project::read_goal_for_job(tx, job.id, host, task, source).await?;
            let note = match goal {
                Some(data) => format!("本项目的目标资料（仅供核对，以当前正式要求为准）：{data}"),
                None => "未找到可查阅的项目目标记录。".to_owned(),
            };
            resume(tx, job.id, &format!("{progress}\n{note}")).await
        }
        Some(Coordination::ReadMaterial { material, progress }) => {
            let note = if crate::project::read_for_job(tx, job.id, host, material).await? {
                "本次查阅的资料已附在当前工作中，任务指定版本保持不变。"
            } else {
                "资料不可读或超过单次预览上限。"
            };
            resume(tx, job.id, &format!("{progress}\\n{note}")).await
        }
        Some(Coordination::RequestInputReview {
            source,
            submission,
            output,
            question,
            progress,
        }) => {
            // Re-resolve the current binding at the checkpoint. Neither a recipient
            // nor a replacement value can be supplied by the requester.
            let inputs = crate::input_reminders::accepted_inputs(&mut **tx, job).await?;
            let task = source.to_string();
            let source_entry = inputs
                .iter()
                .find(|item| {
                    item["source"] == task
                        && item["submission"] == submission
                        && item["output"] == output
                })
                .and_then(|item| Some((item["employee"].as_str()?.parse::<Uuid>().ok()?, item)));
            let Some((reviewer, item)) = source_entry else {
                return resume(tx, job.id, &format!("{progress}\n复核未发出，来源版本、授权或原交付人已变化。请核对最新输入并向负责人报告，不能自行改值。")).await;
            };
            let subject = ai_company_application::action::input_review_subject(item);
            let topic = format!(
                "{subject}已验收的值或摘要为 {}。请说明原结论、依据和是否建议修订。\n{question}",
                item["value"]
            );
            send_support(tx, job, &[reviewer], &topic, &[], 30, &progress).await
        }
        Some(Coordination::RequestSupport {
            recipients,
            topic,
            materials,
            minutes,
            progress,
        }) => send_support(tx, job, &recipients, &topic, &materials, minutes, &progress).await,
        Some(Coordination::CheckSupport) => {
            sqlx::query(
                "UPDATE employee_plans SET support_tools=true WHERE job_id=$1
                AND NOT support_tools AND id IN (SELECT id FROM live_support) RETURNING id",
            )
            .bind(job.id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::StaleVersion)?;
            resume(tx, job.id, "已接下本次独立核查。").await
        }
        Some(Coordination::DeclineSupport) => {
            sqlx::query(
                "UPDATE employee_plans SET closed_at=now(),outcome='cancelled'
                WHERE job_id=$1 AND id IN (SELECT id FROM live_support) RETURNING id",
            )
            .bind(job.id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::StaleVersion)?;
            sqlx::query("UPDATE runtime_jobs SET state='done',progress='' WHERE id=$1")
                .bind(job.id)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            Ok(())
        }
        Some(Coordination::RequestAccess {
            kind,
            request,
            progress,
        }) => {
            sqlx::query("WITH pending AS (
                UPDATE runtime_jobs j SET owner_request=$2,progress=$3,access_kind=$4
                FROM project_job_scope p WHERE j.id=$1 AND j.id=p.job_id AND j.state='waiting'
                 AND j.purpose IN ('execute','integrate')
                RETURNING j.id,j.employment_id,j.task_id,j.task_version,j.steps)
                INSERT INTO audit_records(actor_type,actor_agent_id,action,target_type,target_id,after)
                SELECT 'agent',e.agent_id,'access.request','runtime_job',p.id,
                    jsonb_build_object('kind',$4::text,'request',$2::text,'step',p.steps,
                    'employee',p.employment_id,'task',p.task_id,'version',p.task_version)
                FROM pending p JOIN employments e ON e.id=p.employment_id RETURNING target_id")
                .bind(job.id).bind(request.trim()).bind(progress).bind(kind)
                .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
            Ok(())
        }
        Some(Coordination::RequestHelp { request, progress }) => {
            sqlx::query("UPDATE runtime_jobs SET owner_request=$2,progress=$3
                WHERE id=$1 AND state='waiting' AND purpose IN ('execute','integrate') RETURNING id")
                .bind(job.id).bind(request.trim()).bind(progress)
                .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
            Ok(())
        }
        Some(Coordination::CancelPlan { plan_id, progress }) => {
            let changed = sqlx::query(
                "UPDATE employee_plans SET closed_at=now(),outcome='cancelled'
                WHERE id=$1 AND employment_id=$2 AND automatic AND task_id IS NOT DISTINCT FROM $3
                AND ready_at IS NULL AND closed_at IS NULL AND pattern_id IS NULL AND consultation IS NULL AND NOT input_reminder AND inspection_snapshot IS NULL
                AND NOT EXISTS(SELECT FROM project_members m WHERE m.invitation=employee_plans.id)",
            )
            .bind(plan_id)
            .bind(host)
            .bind(task)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
            let result = if changed.rows_affected() == 1 {
                "计划已取消"
            } else {
                "找不到可取消的待办计划"
            };
            resume(tx, job.id, &format!("{progress}\n{result}。")).await
        }
        Some(Coordination::Schedule { plan, progress }) => {
            let Some(plan) = plan.into_plan(task) else {
                return resume(
                    tx,
                    job.id,
                    "个人计划无效，请指定标题、正整数分钟或可用的唤醒事件。",
                )
                .await;
            };
            if crate::agenda::insert(tx, job.employment, &plan)
                .await?
                .is_none()
            {
                return resume(tx, job.id, "未能安排计划，请核对任职和任务状态。").await;
            }
            if job.purpose == "agenda" && !sqlx::query_scalar::<_,bool>(
                 "SELECT EXISTS(SELECT FROM employee_plans WHERE job_id=$1 AND consultation IS NOT NULL)")
                 .bind(job.id).fetch_one(&mut **tx).await.map_err(db_error)? {
                sqlx::query("UPDATE runtime_jobs SET state='done',progress=$2 WHERE id=$1")
                    .bind(job.id)
                    .bind(&progress)
                    .execute(&mut **tx)
                    .await
                    .map_err(db_error)?;
                return crate::agenda::finish(tx, job, &progress).await;
            }
            resume(
                tx,
                job.id,
                &format!("{progress}\n个人计划已登记，请继续原工作。"),
            )
            .await
        }
        Some(Coordination::Message {
            recipient,
            body,
            progress,
        }) => {
            let sent=sqlx::query("INSERT INTO employee_messages(sender_id,recipient_id,request_id,body)
                SELECT $1,id,gen_random_uuid(),$3 FROM employments WHERE id=$2 AND status='active' FOR SHARE")
                .bind(host).bind(recipient).bind(body).execute(&mut **tx).await.map_err(db_error)?;
            let receipt = if sent.rows_affected() == 1 {
                "消息已发出"
            } else {
                "收件人不可用，未发送"
            };
            resume(tx, job.id, &format!("{progress}\n{receipt}。")).await
        }
        Some(Coordination::Meet {
            topic,
            invitees,
            progress,
            after_minutes,
            materials,
        }) => {
            let request = Booking {
                origin: job.id,
                scope: task,
                host,
                guests: invitees,
                topic,
                delay: after_minutes,
                materials,
            };
            let Some(start) = request.reserve(tx).await? else {
                return resume(
                    tx,
                    job.id,
                    &format!("{progress}\n邀请未发出，请检查在职名单和会议材料。"),
                )
                .await;
            };
            if after_minutes > 0 {
                return resume(
                    tx,
                    job.id,
                    &format!("{progress}\n已预约 {start}，无需重复预约。请继续工作。"),
                )
                .await;
            }
            sqlx::query("UPDATE runtime_jobs SET progress=$2 WHERE id=$1")
                .bind(job.id)
                .bind(progress)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            Ok(())
        }
        Some(
            command @ (Coordination::Iterate { .. }
            | Coordination::AppendTask { .. }
            | Coordination::ReportIssue { .. }),
        ) => {
            use ai_company_application::{employee::EmployeeToolError, project::Iteration};
            use sqlx::Acquire;
            let (work,version,project):(Uuid,i32,Option<Uuid>)=sqlx::query_as(
                "SELECT t.id,t.version,t.project_id FROM runtime_jobs j JOIN tasks t ON t.id=j.task_id
                 WHERE j.id=$1 AND t.version=j.task_version FOR UPDATE OF t")
                .bind(job.id).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
            let actor = Participant::Employee(job.employment);
            let mut save = tx.begin().await.map_err(db_error)?;
            let report = matches!(command, Coordination::ReportIssue { .. });
            let (op, note) = match command {
                Coordination::Iterate {
                    task_id,
                    affected,
                    progress,
                } => (
                    Iteration::Reopen {
                        parent: work,
                        expected: version,
                        task_id,
                        affected,
                        reason: progress.clone(),
                    },
                    progress,
                ),
                Coordination::AppendTask {
                    work: extra,
                    progress,
                } => (
                    Iteration::Append {
                        parent: work,
                        expected: version,
                        work: extra,
                    },
                    progress,
                ),
                Coordination::ReportIssue {
                    description,
                    progress,
                } => (
                    Iteration::Report {
                        task_id: work,
                        description,
                    },
                    progress,
                ),
                _ => unreachable!(),
            };
            let result = if let Some(pid) = project {
                crate::iteration::apply(&mut save, actor, pid, op).await
            } else if let Iteration::Reopen {
                task_id,
                affected,
                reason,
                ..
            } = op
            {
                crate::iteration::reopen(&mut save, actor, work, task_id, affected, &reason).await
            } else {
                Err(EmployeeToolError::Forbidden)
            };
            match result {
                Ok(info) => {
                    save.commit().await.map_err(db_error)?;
                    if report {
                        return resume(tx, job.id, &format!("{note}\n已登记问题 {info}")).await;
                    }
                    sqlx::query("UPDATE runtime_jobs SET state='done' WHERE id=$1")
                        .bind(job.id)
                        .execute(&mut **tx)
                        .await
                        .map_err(db_error)?;
                    Ok(())
                }
                Err(EmployeeToolError::Store(err)) => Err(err),
                Err(_) => {
                    save.rollback().await.map_err(db_error)?;
                    resume(tx,job.id,"无法重开或追加任务。请核对直属人员、需求片段及全部受影响的下游任务，确认后再操作。").await
                }
            }
        }
        None => {
            resume(
                tx,
                job.id,
                "协调请求无效，请检查议题、任职 UUID 和参数，或继续原任务。",
            )
            .await
        }
    }
}

pub(super) async fn close(
    tx: &mut Tx<'_>,
    id: Uuid,
    conclusion: &str,
    has_minutes: bool,
) -> StoreResult<()> {
    let result=sqlx::query("UPDATE project_dialogues SET closed_at=now(),conclusion=$2,has_minutes=$3 WHERE id=$1 AND closed_at IS NULL")
        .bind(id)
        .bind(conclusion)
        .bind(has_minutes)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    if result.rows_affected() == 0 {
        return Ok(());
    }
    sqlx::query(
        "UPDATE meetings SET cancelled=cancelled OR starts_at>=now(),
        ends_at=CASE WHEN starts_at<now() THEN least(now(),ends_at) ELSE ends_at END WHERE id=$1",
    )
    .bind(id)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    sqlx::query("UPDATE runtime_jobs j SET state='ready',updated_at=now(),queue_position=DEFAULT,
        progress=j.progress||E'\n会议结果（仅作参考，原要求不变）：'||d.conclusion
        FROM project_dialogues d WHERE d.id=$1 AND d.blocking AND j.id=d.origin AND j.state='waiting'")
        .bind(id).execute(&mut **tx).await.map_err(db_error)?;
    sqlx::query("INSERT INTO employee_messages(sender_id,recipient_id,request_id,system_notice,body)
        SELECT m.host,p,gen_random_uuid(),true,jsonb_build_object('meeting_id',m.id,'topic',m.topic,'conclusion',d.conclusion)::text
        FROM meetings m JOIN project_dialogues d ON d.id=m.id CROSS JOIN LATERAL unnest(m.accepted) p
        WHERE m.id=$1 AND p<>m.host").bind(id).execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

pub(super) async fn advance_origin(tx: &mut Tx<'_>, job: Uuid) -> StoreResult<()> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM project_dialogues WHERE origin=$1 AND closed_at IS NULL",
    )
    .bind(job)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    for id in ids {
        close(tx, id, "个人计划已结束。", false).await?;
    }
    Ok(())
}

pub(super) async fn advance(tx: &mut Tx<'_>, only: Option<Uuid>) -> StoreResult<()> {
    let rows=sqlx::query("SELECT m.*,d.round_no,d.scope_task,now()>=m.starts_at AS due,
        EXISTS(SELECT FROM runtime_jobs pending JOIN employments e ON e.id=pending.employment_id AND e.status='active'
            WHERE pending.meeting_id=m.id AND pending.state IN ('ready','failed','waiting')) AS pending,
        m.cancelled OR now()>=m.ends_at OR NOT EXISTS(SELECT FROM employments WHERE id=m.host AND status='active')
        OR (d.scope_task IS NOT NULL AND NOT EXISTS(
            SELECT FROM tasks t JOIN employments h ON h.id=t.assignee AND h.status='active'
            WHERE t.id=d.scope_task AND t.assignee=m.host AND t.state IN ('working','blocked')))
        OR (d.blocking AND NOT EXISTS(SELECT FROM scoped_runtime_jobs j WHERE j.id=d.origin AND j.state='waiting')) AS expired
        FROM project_dialogues d JOIN meetings m ON m.id=d.id WHERE d.closed_at IS NULL AND ($1::uuid IS NULL OR d.id=$1)
        ORDER BY m.id FOR UPDATE OF m,d SKIP LOCKED").bind(only).fetch_all(&mut **tx).await.map_err(db_error)?;
    for row in rows {
        let id: Uuid = row.get("id");
        if row.get::<bool, _>("expired") {
            close(tx, id, "会议取消、过期或原任务已变更，未形成决议。", false).await?;
            continue;
        }
        if !row.get::<bool, _>("due") || row.get::<bool, _>("pending") {
            continue;
        }
        let host: Uuid = row.get("host");
        let mut round: i32 = row.get("round_no");
        let mut guests:Vec<Uuid>=sqlx::query_scalar("SELECT e.id FROM meetings m JOIN employments e ON e.id=ANY(m.participants)
            WHERE m.id=$1 AND e.status='active' AND e.id<>m.host ORDER BY array_position(m.participants,e.id)")
            .bind(id).fetch_all(&mut **tx).await.map_err(db_error)?;
        let turns = sqlx::query(
            "SELECT j.employment_id,j.state,j.dialogue_round,j.progress,a.name FROM runtime_jobs j
            JOIN employments e ON e.id=j.employment_id JOIN agents a ON a.id=e.agent_id
            WHERE j.meeting_id=$1 ORDER BY j.dialogue_round,j.queue_position",
        )
        .bind(id)
        .fetch_all(&mut **tx)
        .await
        .map_err(db_error)?;
        let mut history = Vec::new();
        let mut spoke = Vec::new();
        // Existing API acceptances are final. Other invitees decide for themselves.
        if round == 0 {
            spoke = row.get("accepted");
        }
        let mut questions = Vec::new();
        let mut resolved = Vec::new();
        let mut previous_answers = std::collections::HashMap::new();
        let mut repeated = 0;
        let mut end = None;
        for t in turns {
            let who: Uuid = t.get("employment_id");
            let state: &str = t.get("state");
            let n: i32 = t.get("dialogue_round");
            if state != "done" {
                if who == host || guests.contains(&who) {
                    end = Some(("发言失败，会议结束。".to_owned(), false));
                }
                continue;
            }
            let data: Value = serde_json::from_str(t.get("progress")).unwrap_or_default();
            let speech = data["progress"].as_str().unwrap_or_default();
            let question = data["question"].as_str().unwrap_or_default();
            if n == 0 {
                if data["action"] != "accept" {
                    guests.retain(|x| *x != who);
                }
            } else {
                history.push(json!({"speaker":t.get::<&str,_>("name"),"id":who,"round":n,"speech":speech,"question":question}));
                if n == round - 1 && who != host {
                    previous_answers.insert(who, speech.trim().to_owned());
                }
                if n < round && who == host && !question.is_empty() {
                    questions.push(question.to_owned());
                }
            }
            if n == round {
                spoke.push(who);
                if who == host {
                    if data["action"] == "continue"
                        && ai_company_application::meeting::new_question(question, &questions)
                    {
                        round += 1;
                        spoke.clear();
                        resolved.clear();
                        repeated = 0;
                    } else {
                        end = Some((speech.to_owned(), true));
                    }
                } else if guests.contains(&who) {
                    if data["action"] == "resolved" {
                        resolved.push(format!("{}：{speech}", t.get::<&str, _>("name")));
                    }
                    if previous_answers
                        .get(&who)
                        .is_some_and(|old| old == speech.trim())
                    {
                        repeated += 1;
                    }
                }
            }
        }
        if !guests.is_empty() && resolved.len() == guests.len() {
            end = Some((
                format!("参会人均表示议题已解决。\n{}", resolved.join("\n")),
                true,
            ));
        }
        if end.is_none() && !guests.is_empty() && repeated == guests.len() {
            end = Some((
                "本轮发言均与上轮相同，讨论结束，未形成新决定。".into(),
                false,
            ));
        }
        if let Some((summary, has_minutes)) = end {
            close(tx, id, &summary, has_minutes).await?;
            continue;
        }
        if guests.is_empty() {
            close(tx, id, "没有在职同事接受邀请，未形成决议。", false).await?;
            continue;
        }
        if round == 0 && guests.iter().all(|p| spoke.contains(p)) {
            round = 1;
            spoke.clear();
            sqlx::query("UPDATE meetings SET accepted=array_prepend(host,$2::uuid[]),participants=array_prepend(host,$2::uuid[]) WHERE id=$1")
                .bind(id).bind(&guests).execute(&mut **tx).await.map_err(db_error)?;
        }
        let speaker = guests
            .iter()
            .find(|p| !spoke.contains(p))
            .copied()
            .unwrap_or(host);
        let phase = if round == 0 {
            "invite"
        } else if speaker == host {
            "chair"
        } else {
            "speak"
        };
        let mine: Value = sqlx::query_scalar(
            "SELECT coalesce(jsonb_agg(jsonb_build_object(
            'objective',t.objective,'state',t.state) ORDER BY t.id),'[]')
            FROM project_tasks anchor JOIN project_tasks related USING(root_id)
            JOIN tasks t ON t.id=related.task_id
            WHERE anchor.task_id=$1 AND t.assignee=$2 AND t.state<>'completed'",
        )
        .bind(row.get::<Option<Uuid>, _>("scope_task"))
        .bind(speaker)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        let chair: String = sqlx::query_scalar(
            "SELECT a.name FROM agents a JOIN employments e ON e.agent_id=a.id WHERE e.id=$1",
        )
        .bind(host)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        let data = json!({"dialogue":phase,"host_name":chair,"my_tasks":mine,"meeting_id":id,"host":host,"topic":row.get::<&str,_>("topic"),"round":round,"history":history});
        sqlx::query("UPDATE project_dialogues SET round_no=$2 WHERE id=$1")
            .bind(id)
            .bind(round)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        sqlx::query("INSERT INTO runtime_jobs(employment_id,prompt,meeting_turn,purpose,meeting_id,dialogue_round)
            VALUES($1,$2,true,'meeting',$3,$4) ON CONFLICT DO NOTHING")
            .bind(speaker).bind(data.to_string()).bind(id).bind(round).execute(&mut **tx).await.map_err(db_error)?;
    }
    Ok(())
}
