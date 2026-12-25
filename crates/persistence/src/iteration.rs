//! Revision decisions use the same task, membership and version checks for
//! a human client and a worker. No workflow is selected by department name.
use crate::{
    material::principal,
    project::{audit, lock_project},
    repository::db_error,
    task::{check_resources, insert_proposal, load_brief, record, validate_scope},
};
use ai_company_application::{
    context::{child_brief, Source},
    employee::{EmployeeToolError as Error, Result},
    project::{AccessDecision, ExtraWork, InputReplacement, InputUpdate, Iteration},
    task::{Proposal, TaskError},
};
use ai_company_domain::{identity::TaskId, task::Participant, EmploymentId};
use serde_json::{json, Value};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;
type Tx<'a> = Transaction<'a, Postgres>;

fn mapped(err: TaskError) -> Error {
    match err {
        TaskError::Store(error) => Error::Store(error),
        TaskError::Forbidden => Error::Forbidden,
        TaskError::NotFound => Error::NotFound,
        _ => Error::Invalid,
    }
}
fn required(text: &str) -> Result<()> {
    if text.trim().is_empty() || text.contains('\0') || text.chars().count() > 4000 {
        return Err(Error::Invalid);
    }
    Ok(())
}
async fn parent_lock(
    tx: &mut Tx<'_>,
    project: Option<Uuid>,
    id: Uuid,
    employee: Uuid,
    version: i32,
) -> Result<()> {
    sqlx::query("SELECT id FROM tasks WHERE id=$1 AND assignee=$2 AND version=$3
        AND state='working' AND pending_kickoff IS NULL AND candidate IS NULL AND pending_objective IS NULL
        AND project_id IS NOT DISTINCT FROM $4 AND ($4 IS NULL OR EXISTS(SELECT FROM active_project_members m
         WHERE m.project_id=$4 AND m.employee=$2 AND m.support_until IS NULL)) FOR UPDATE")
        .bind(id).bind(employee).bind(version).bind(project).fetch_optional(&mut **tx).await.map_err(db_error)?
        .ok_or(Error::Conflict)?;
    Ok(())
}

pub(super) async fn changed(
    tx: &mut Tx<'_>,
    actor: Participant,
    id: Uuid,
    action: &str,
    note: &str,
) -> Result<()> {
    sqlx::query("UPDATE tasks SET version=version+1 WHERE id=$1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    record(tx, actor, TaskId::from_uuid(id), action, note).await?;
    Ok(())
}

async fn append(
    tx: &mut Tx<'_>,
    actor: Participant,
    parent: Uuid,
    work: ExtraWork,
) -> Result<Value> {
    required(&work.objective)?;
    let base = load_brief(tx, parent).await?;
    let brief = child_brief(base.as_ref(), Some(&work.brief))
        .map_err(|_| Error::Invalid)?
        .ok_or(Error::Invalid)?;
    validate_scope(tx, &brief, &work.objective, &work.criteria)
        .await
        .map_err(mapped)?;
    let id = TaskId::generate();
    let proposal = Proposal {
        parent: Some(TaskId::from_uuid(parent)),
        candidate: EmploymentId::from_uuid(work.employee),
        objective: work.objective,
        criteria: work.criteria,
        dependencies: work
            .dependencies
            .into_iter()
            .map(TaskId::from_uuid)
            .collect(),
    };
    insert_proposal(id, tx, actor, proposal, Some(brief), false)
        .await
        .map_err(mapped)?;
    let mut names = std::collections::HashSet::new();
    for (n, b) in work.bindings.into_iter().enumerate() {
        b.validate().map_err(mapped)?;
        if b.expected != n as i32 + 1 || !names.insert(b.input.clone()) {
            return Err(Error::Invalid);
        }
        let value:Option<Value>=sqlx::query_scalar(
            "SELECT s.outputs->$3::text FROM tasks c JOIN latest_submission s ON s.task_id=c.id
             WHERE c.id=$1 AND c.parent_id=$2 AND c.state='completed'
               AND NOT EXISTS(SELECT FROM task_bindings x WHERE x.source=$1 AND x.output_name=$3 AND x.kind<>$4)")
             .bind(b.source).bind(parent).bind(&b.output).bind(&b.kind)
             .fetch_optional(&mut **tx).await.map_err(db_error)?.flatten();
        if !value.is_some_and(|v| ai_company_application::delivery::matches_kind(&v, &b.kind)) {
            return Err(Error::Invalid);
        }
        crate::delivery::insert_binding(tx, actor, id, b).await?;
    }
    changed(
        tx,
        actor,
        parent,
        "append_task",
        &id.into_uuid().to_string(),
    )
    .await?;
    Ok(json!({"id":id.into_uuid()}))
}

/// Reopen the transitive dependency set together or change nothing. Never
/// invalidate an accepted consumer based on an implicit or stale confirmation.
pub(super) async fn reopen(
    tx: &mut Tx<'_>,
    actor: Participant,
    parent: Uuid,
    target: Uuid,
    mut approved: Vec<Uuid>,
    reason: &str,
) -> Result<Value> {
    required(reason)?;
    let Participant::Employee(manager) = actor else {
        return Err(Error::Forbidden);
    };
    let manager = manager.into_uuid();
    let mut ids: Vec<Uuid> = sqlx::query_scalar("SELECT impacted_tasks($1)")
        .bind(target)
        .fetch_all(&mut **tx)
        .await
        .map_err(db_error)?;
    ids.sort_unstable();
    approved.sort_unstable();
    if ids != approved {
        return Err(Error::Conflict);
    }
    ids.insert(0, target);
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT t.id,t.assignee FROM tasks t JOIN employments e ON e.id=t.assignee
        WHERE t.parent_id=$1 AND t.id=ANY($2) AND t.state='completed' AND e.status='active'
        AND e.id IN (SELECT task_recipients($1,$3))
        AND NOT EXISTS(SELECT FROM task_bindings b WHERE b.source=t.id AND b.target<>$1
           AND NOT (b.target=ANY($2))) ORDER BY t.id FOR UPDATE OF t",
    )
    .bind(parent)
    .bind(&ids)
    .bind(manager)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    if rows.len() != ids.len() {
        return Err(Error::Conflict);
    }
    for (id, employee) in rows {
        let note = if id == target {
            reason.to_owned()
        } else {
            format!("依赖的成果 {target} 正在修订，请在新版本验收后复核本项交付。")
        };
        sqlx::query("UPDATE tasks SET state='working',delivery=NULL,version=version+1 WHERE id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        record(tx, actor, TaskId::from_uuid(id), "iterate", &note).await?;
        sqlx::query(
            "INSERT INTO employee_messages(sender_id,recipient_id,request_id,body,system_notice)
             VALUES($1,$2,gen_random_uuid(),$3,true)",
        )
        .bind(manager)
        .bind(employee)
        .bind(format!("任务 {id} 已重新打开。{note}"))
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    }
    changed(
        tx,
        actor,
        parent,
        "iteration_requested",
        &format!("{target} {reason}"),
    )
    .await?;
    Ok(json!({"reopened":ids}))
}

// An owner may repair a pending handoff, never discard a running employee's
// checkpoint, reopen a submission, or silently drop a forwarded obligation.
async fn editable(tx: &mut Tx<'_>, pid: Uuid, task: Uuid, expected: Option<i32>) -> Result<Uuid> {
    let parent = sqlx::query_scalar(
        "SELECT t.parent_id FROM tasks t JOIN tasks p ON p.id=t.parent_id
         WHERE t.id=$1 AND t.project_id=$2 AND ($3::int IS NULL OR t.version=$3)
           AND p.state IN ('working','blocked') AND t.state IN ('proposed','working','blocked')
           AND t.pending_objective IS NULL AND (t.candidate IS NULL OR t.state='proposed')
         FOR UPDATE OF p,t",
    )
    .bind(task)
    .bind(pid)
    .bind(expected)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(Error::Conflict)?;
    let busy: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM tasks t JOIN runtime_jobs j ON j.task_id=t.id AND j.task_version=t.version
         WHERE t.id=$1 AND j.purpose IN ('plan','execute','integrate','unblock','kickoff')
           AND (j.state<>'done' OR j.purpose IN ('execute','integrate','unblock')))")
        .bind(task).fetch_one(&mut **tx).await.map_err(db_error)?;
    if busy {
        return Err(Error::Conflict);
    }
    Ok(parent)
}

async fn replace_input(
    tx: &mut Tx<'_>,
    actor: Participant,
    pid: Uuid,
    update: InputUpdate,
) -> Result<Value> {
    use ai_company_application::delivery::matches_kind;
    let InputUpdate {
        task_id: task,
        expected,
        ref input,
        replacement,
        reason,
    } = update;
    required(&reason)?;
    let parent = editable(tx, pid, task, Some(expected)).await?;
    let previous: Value = sqlx::query_scalar(
        "SELECT to_jsonb(b) FROM task_bindings b WHERE target=$1 AND input_name=$2 FOR UPDATE",
    )
    .bind(task)
    .bind(input)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(Error::Conflict)?;
    let kind = previous["kind"].as_str().unwrap();
    let phase = previous["required_at"].as_str().unwrap();
    let affected: Vec<Uuid> = sqlx::query_scalar(
        "SELECT r.target FROM input_routes r JOIN tasks t ON t.id=r.target
         WHERE r.binding_task=$1 AND r.input_name=$2 AND r.target<>$1 AND t.state<>'declined' ORDER BY r.target")
        .bind(task).bind(input).fetch_all(&mut **tx).await.map_err(db_error)?;
    for child in &affected {
        editable(tx, pid, *child, None).await?;
    }
    match &replacement {
        InputReplacement::Owner { value } => {
            if !matches!(kind, "integer" | "text") || !matches_kind(value, kind) {
                return Err(Error::Invalid);
            }
            sqlx::query(
                "UPDATE task_bindings SET source=NULL, owner_value=$3,owner_version=$4
                WHERE target=$1 AND input_name=$2",
            )
            .bind(task)
            .bind(input)
            .bind(value)
            .bind(expected + 1)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        }
        InputReplacement::Binding {
            source,
            output,
            required_at,
        } => {
            if !matches!(required_at.as_str(), "execute" | "integrate") || *source == task {
                return Err(Error::Invalid);
            }
            let (state, value): (String,Option<Value>) = sqlx::query_as(
                "SELECT s.state,l.outputs->$3::text FROM tasks s LEFT JOIN latest_submission l ON l.task_id=s.id
                 WHERE s.parent_id=$1 AND s.id=$2 AND s.project_id=$4 AND s.state<>'declined'
                  AND s.brief->'outputs' ? $3 AND NOT EXISTS(SELECT FROM impacted_tasks($5) i WHERE i=$2)
                  AND NOT EXISTS(SELECT FROM task_bindings WHERE source=$2 AND output_name=$3 AND kind<>$6)
                  AND ($7 OR NOT EXISTS(SELECT FROM whole_assignments w JOIN tasks c ON c.id=w.id
                      WHERE w.parent_id=$5 AND c.state<>'declined')) FOR UPDATE OF s")
                .bind(parent).bind(source).bind(output).bind(pid).bind(task).bind(kind).bind(phase==required_at)
                .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
            if matches!(state.as_str(), "submitted" | "completed")
                && !value.is_some_and(|v| matches_kind(&v, kind))
            {
                return Err(Error::Invalid);
            }
            sqlx::query("UPDATE task_bindings SET source=$3,output_name=$4,required_at=$5,owner_value=NULL,owner_version=NULL
                WHERE target=$1 AND input_name=$2")
                .bind(task).bind(input).bind(source).bind(output).bind(required_at).execute(&mut **tx).await.map_err(db_error)?;
        }
    }
    for id in std::iter::once(&task).chain(&affected) {
        changed(
            tx,
            actor,
            *id,
            "replace_input",
            &format!("{input} · {reason}"),
        )
        .await?;
    }
    Ok(
        json!({"task":task,"version":expected+1,"previous":previous,"replacement":replacement,
              "affected":affected,"reason":reason}),
    )
}

async fn decide_access(
    tx: &mut Tx<'_>,
    actor: Participant,
    pid: Uuid,
    decision: AccessDecision,
) -> Result<Value> {
    use ai_company_application::project::{Audience, Change};
    let AccessDecision {
        job,
        step,
        approve,
        material,
        note,
    } = decision;
    required(&note)?;
    let (employee, kind, request, task, version): (Uuid, String, String, Uuid, i32) =
        sqlx::query_as(
            "SELECT j.employment_id,j.access_kind,j.owner_request,t.id,t.version
         FROM runtime_jobs j JOIN scoped_runtime_jobs s ON s.id=j.id
         JOIN tasks t ON t.id=j.task_id AND j.task_version=t.version
         JOIN employments e ON e.id=j.employment_id
         WHERE j.id=$1 AND j.steps=$2 AND t.project_id=$3 AND j.state='waiting'
           AND j.access_kind IS NOT NULL AND t.assignee=j.employment_id
         FOR UPDATE OF j,t FOR SHARE OF e",
        )
        .bind(job)
        .bind(step)
        .bind(pid)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(Error::Conflict)?;
    if material.is_some() != (approve && kind == "material") {
        return Err(Error::Invalid);
    }
    let outcome = if let Some(material) = material {
        let (expected,readers):(i32,Option<Vec<Uuid>>)=sqlx::query_as(
            "SELECT audience_version,readers FROM project_library WHERE project_id=$1 AND material_id=$2 FOR UPDATE")
            .bind(pid).bind(material).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
        if let Some(mut employees) = readers {
            if !employees.contains(&employee) {
                employees.push(employee);
                crate::project::change(
                    tx,
                    actor,
                    pid,
                    Change::Access {
                        material,
                        expected,
                        audience: Audience::Named { employees },
                    },
                )
                .await?;
            }
        }
        format!("已获准阅读项目资料 {material}，可用 read_material 查阅。")
    } else if approve {
        "所有者已批准并确认环境资源已准备，请在当前权限下核实。".into()
    } else {
        "所有者驳回申请，原有授权不变。".into()
    };
    sqlx::query("UPDATE runtime_jobs SET state='ready',access_kind=NULL,owner_request=NULL,queue_position=DEFAULT,
        updated_at=now(),progress=progress || chr(10) || $2 WHERE id=$1")
        .bind(job).bind(format!("{outcome} {note}")).execute(&mut **tx).await.map_err(db_error)?;
    Ok(
        json!({"job":job,"step":step,"employee":employee,"task":task,"version":version,
        "kind":kind,"request":request,"approve":approve,"material":material,"note":note}),
    )
}

pub(super) async fn apply(
    tx: &mut Tx<'_>,
    actor: Participant,
    pid: Uuid,
    op: Iteration,
) -> Result<Value> {
    let (owner, employee) = principal(tx, actor).await?;
    let lead = lock_project(tx, pid).await?;
    let (event, info) = match op {
        Iteration::Dependency {
            task_id,
            expected,
            prerequisite,
            required: add,
            reason,
        } => {
            owner.ok_or(Error::Forbidden)?;
            required(&reason)?;
            let parent = editable(tx, pid, task_id, Some(expected)).await?;
            let result = if add {
                sqlx::query("INSERT INTO task_dependencies(task_id,prerequisite)
                    SELECT $1,id FROM tasks WHERE id=$2 AND parent_id=$3 AND id<>$1 AND project_id=$4
                    AND state<>'declined' AND NOT EXISTS(SELECT FROM impacted_tasks($1) i WHERE i=$2)
                    ON CONFLICT DO NOTHING")
                    .bind(task_id).bind(prerequisite).bind(parent).bind(pid).execute(&mut **tx).await
            } else {
                sqlx::query("DELETE FROM task_dependencies WHERE task_id=$1 AND prerequisite=$2")
                    .bind(task_id).bind(prerequisite).execute(&mut **tx).await
            }.map_err(db_error)?;
            if result.rows_affected() != 1 {
                return Err(Error::Conflict);
            }
            changed(tx, actor, task_id, "dependency", &reason).await?;
            (
                "project.dependency",
                json!({"task":task_id,"version":expected+1,"prerequisite":prerequisite,"required":add,"reason":reason}),
            )
        }
        Iteration::ReplaceInput(update) => {
            owner.ok_or(Error::Forbidden)?;
            (
                "project.replace_input",
                replace_input(tx, actor, pid, update).await?,
            )
        }
        Iteration::DecideAccess(decision) => {
            owner.ok_or(Error::Forbidden)?;
            (
                "project.access_decision",
                decide_access(tx, actor, pid, decision).await?,
            )
        }
        Iteration::Verify {
            task_id,
            version,
            report,
        } => {
            if !report.valid() {
                return Err(Error::Invalid);
            }
            let id:Uuid=sqlx::query_scalar("INSERT INTO delivery_checks(task_id,version,employee,owner_id,report)
                SELECT s.task_id,s.version,$4,$5,$6 FROM task_submissions s JOIN tasks t ON t.id=s.task_id
                LEFT JOIN tasks parent ON parent.id=t.parent_id
                JOIN projects p ON p.id=t.project_id
                WHERE s.task_id=$1 AND s.version=$2 AND p.id=$3 AND
                 (p.owner_id=$5 OR ($4 IN(t.assignee,parent.assignee) AND EXISTS(
                 SELECT FROM active_project_members m WHERE m.project_id=p.id AND m.employee=$4)))
                FOR SHARE OF t RETURNING id")
                .bind(task_id).bind(version).bind(pid).bind(employee).bind(owner).bind(sqlx::types::Json(report))
                .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Forbidden)?;
            (
                "project.verify",
                json!({"id":id,"task":task_id,"version":version}),
            )
        }
        Iteration::Append {
            parent,
            expected,
            work,
        } => {
            parent_lock(
                tx,
                Some(pid),
                parent,
                employee.ok_or(Error::Forbidden)?,
                expected,
            )
            .await?;
            ("project.append", append(tx, actor, parent, *work).await?)
        }
        Iteration::Reopen {
            parent,
            expected,
            task_id,
            affected,
            reason,
        } => {
            parent_lock(
                tx,
                Some(pid),
                parent,
                employee.ok_or(Error::Forbidden)?,
                expected,
            )
            .await?;
            (
                "project.reopen",
                reopen(tx, actor, parent, task_id, affected, &reason).await?,
            )
        }
        Iteration::Report {
            task_id,
            description,
        } => {
            required(&description)?;
            let id:Uuid=sqlx::query_scalar("INSERT INTO project_issues(project_id,task_id,reported_version,reporter,description)
              SELECT t.project_id,t.id,t.version,$3,$4 FROM tasks t LEFT JOIN tasks p ON p.id=t.parent_id
              WHERE t.id=$1 AND t.project_id=$2 AND ($3::uuid IS NULL OR ($3 IN(t.assignee,p.assignee)
               AND EXISTS(SELECT FROM active_project_members m WHERE m.project_id=$2 AND m.employee=$3)))
              FOR SHARE OF t RETURNING id")
              .bind(task_id).bind(pid).bind(employee).bind(description.trim())
              .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Forbidden)?;
            ("project.issue", json!({"id":id,"task":task_id}))
        }
        Iteration::Resolve { issue, note } => {
            required(&note)?;
            sqlx::query("UPDATE project_issues i SET resolved_version=t.version,resolved_at=now()
                FROM tasks t WHERE i.task_id=t.id AND i.project_id=$1 AND i.id=$2 AND i.resolved_at IS NULL
                AND ($3::uuid IS NULL OR ($3=i.reporter AND EXISTS(SELECT FROM active_project_members m
                  WHERE m.project_id=$1 AND m.employee=$3))) RETURNING i.id")
                .bind(pid).bind(issue).bind(employee).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
            ("project.issue_resolved", json!({"id":issue,"note":note}))
        }
        Iteration::Restore {
            current,
            stage,
            reason,
        } => {
            if owner.is_none() {
                return Err(Error::Forbidden);
            }
            required(&reason)?;
            let snapshots: Value = sqlx::query_scalar(
                "SELECT f.snapshots FROM tasks t JOIN latest_submission s ON s.task_id=t.id
              JOIN task_submissions f ON f.task_id=t.id AND f.version=s.version
              WHERE t.project_id=$1 AND t.id=$2 AND t.parent_id IS NULL AND t.state='completed'",
            )
            .bind(pid)
            .bind(stage)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(Error::Invalid)?;
            sqlx::query("UPDATE projects SET selected_stage=$2 WHERE id=$1 AND selected_stage=$3 AND $2<>$3
              AND NOT EXISTS(SELECT FROM tasks WHERE project_id=$1 AND parent_id IS NULL AND state NOT IN ('completed','declined')) RETURNING id")
              .bind(pid).bind(stage).bind(current).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
            (
                "project.restore",
                json!({"id":stage,"previous":current,"reason":reason,"snapshots":snapshots}),
            )
        }
        Iteration::Revision {
            root,
            expected,
            objective,
            criteria,
            requirement,
            brief,
            reason,
        } => {
            if owner.is_none() {
                return Err(Error::Forbidden);
            }
            required(&objective)?;
            required(&reason)?;
            if !requirement.valid() || brief.source.is_some() {
                return Err(Error::Invalid);
            }
            let row=sqlx::query("SELECT t.state,t.autonomous FROM tasks t JOIN projects p ON p.id=t.project_id
                WHERE t.project_id=$1 AND t.id=$2 AND t.version=$3 AND t.parent_id IS NULL
                AND (t.state='working' OR (t.state='completed' AND p.selected_stage=t.id))
                AND t.candidate IS NULL AND t.pending_objective IS NULL AND t.assignee=p.lead
                AND NOT EXISTS(SELECT FROM tasks busy WHERE busy.project_id=p.id AND busy.id<>t.id
                     AND busy.parent_id IS NULL AND busy.state NOT IN ('completed','declined'))
                AND NOT EXISTS(SELECT FROM hiring_requests WHERE related_task_id=t.id AND status='pending')
                FOR UPDATE OF t")
                .bind(pid).bind(root).bind(expected).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
            let version: i32 = sqlx::query_scalar(
                "SELECT coalesce(max(version),0)+1 FROM requirement_versions WHERE id=$1",
            )
            .bind(pid)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
            let source = Source { id: pid, version };
            let resolved = brief
                .resolve(&source, &requirement.fragments)
                .map_err(|_| Error::Invalid)?;
            resolved
                .validate_scope(&objective, &criteria, &requirement.fragments)
                .map_err(|_| Error::Invalid)?;
            let leader = EmploymentId::from_uuid(lead);
            check_resources(tx, &resolved, Some(pid), leader)
                .await
                .map_err(mapped)?;
            sqlx::query("INSERT INTO requirement_versions(id,version,owner_id,document) VALUES($1,$2,$3,$4)")
                .bind(pid).bind(version).bind(owner).bind(sqlx::types::Json(requirement)).execute(&mut **tx).await.map_err(db_error)?;
            let next = if row.get::<&str, _>("state") == "completed" {
                let id = TaskId::generate();
                let proposal = Proposal {
                    parent: None,
                    candidate: leader,
                    objective,
                    criteria,
                    dependencies: vec![],
                };
                insert_proposal(
                    id,
                    tx,
                    actor,
                    proposal,
                    Some(resolved),
                    row.get("autonomous"),
                )
                .await
                .map_err(mapped)?;
                id.into_uuid()
            } else {
                sqlx::query("UPDATE tasks SET objective=$2,criteria=$3,brief=$4 WHERE id=$1")
                    .bind(root)
                    .bind(objective)
                    .bind(criteria)
                    .bind(sqlx::types::Json(resolved))
                    .execute(&mut **tx)
                    .await
                    .map_err(db_error)?;
                changed(tx, actor, root, "requirement_changed", &reason).await?;
                root
            };
            (
                "project.revision",
                json!({"id":next,"revision":version,"previous":root,"reason":reason}),
            )
        }
    };
    audit(tx, actor, pid, event, info.clone()).await?;
    Ok(info)
}
