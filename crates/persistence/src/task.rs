use crate::{repository::db_error, Database};
use ai_company_application::{
    context::{child_brief, Requirement, ResolvedBrief, Source, TaskBrief},
    ports::{StoreError, StoreResult},
    task::{Event, Proposal, Result, TaskError, TaskStore},
};
use ai_company_domain::{
    calendar::Kickoff,
    identity::TaskId,
    task::{Action, Participant, State, Task},
    EmploymentId, HumanId,
};
use async_trait::async_trait;
use sqlx::{postgres::PgRow, Postgres, Row, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

fn ids(actor: Participant) -> (Option<Uuid>, Option<Uuid>) {
    match actor {
        Participant::Human(h) => (Some(h.into_uuid()), None),
        Participant::Employee(e) => (None, Some(e.into_uuid())),
    }
}

fn participant(human: Option<Uuid>, employee: Option<Uuid>) -> Participant {
    match human {
        Some(id) => Participant::Human(HumanId::from_uuid(id)),
        None => Participant::Employee(EmploymentId::from_uuid(
            employee.expect("child has an assigned parent"),
        )),
    }
}

pub(super) async fn authorize(tx: &mut Tx<'_>, actor: Participant) -> Result<()> {
    let (sql, id) = match actor {
        Participant::Human(h) => (
            "SELECT h.id FROM companies c JOIN human_principals h ON h.id=c.owner_id
            WHERE h.id=$1 AND h.status='active' AND c.status='active' FOR SHARE",
            h.into_uuid(),
        ),
        Participant::Employee(e) => (
            "SELECT id FROM employments WHERE id=$1 AND status='active' FOR SHARE",
            e.into_uuid(),
        ),
    };
    sqlx::query(sql)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(TaskError::Forbidden)?;
    Ok(())
}

fn decode(row: PgRow) -> Task {
    Task {
        pending_kickoff: row
            .get::<Option<&str>, _>("pending_kickoff")
            .map(|s| match s {
                "department" => Kickoff::Department,
                "team" => Kickoff::Team,
                _ => unreachable!("kickoff constraint"),
            }),
        id: TaskId::from_uuid(row.get("id")),
        parent: row
            .get::<Option<Uuid>, _>("parent_id")
            .map(TaskId::from_uuid),
        reviewer: participant(row.get("human_reviewer"), row.get("parent_owner")),
        candidate: row
            .get::<Option<Uuid>, _>("candidate")
            .map(EmploymentId::from_uuid),
        assignee: row
            .get::<Option<Uuid>, _>("assignee")
            .map(EmploymentId::from_uuid),
        objective: row.get("objective"),
        criteria: row.get("criteria"),
        amendment: row
            .get::<Option<String>, _>("pending_objective")
            .map(|objective| ai_company_domain::task::Amendment {
                objective,
                criteria: row.get("pending_criteria"),
            }),
        state: match row.get::<&str, _>("state") {
            "proposed" => State::Proposed,
            "declined" => State::Declined,
            "working" => State::Working,
            "blocked" => State::Blocked,
            "submitted" => State::Submitted,
            "completed" => State::Completed,
            _ => unreachable!("tasks state constraint"),
        },
        dependencies: row
            .get::<Vec<Uuid>, _>("deps")
            .into_iter()
            .map(TaskId::from_uuid)
            .collect(),
        version: row.get("version"),
        delivery: row.get("delivery"),
    }
}

const VISIBLE: &str = "SELECT t.*, p.assignee AS parent_owner,
    ARRAY(SELECT prerequisite FROM task_dependencies WHERE task_id=t.id ORDER BY prerequisite) deps
    FROM tasks t LEFT JOIN tasks p ON p.id=t.parent_id
    WHERE (t.human_reviewer=$1 OR ($2 IN (t.assignee,t.candidate,p.assignee)
        AND (t.project_id IS NULL OR EXISTS(SELECT FROM active_project_members m
            WHERE m.project_id=t.project_id AND m.employee=$2 AND m.support_until IS NULL
            AND m.department_id=CASE WHEN p.assignee=$2 THEN p.project_department_id ELSE t.project_department_id END))))";

pub(super) async fn visible(tx: &mut Tx<'_>, actor: Participant, id: TaskId) -> Result<Task> {
    let (human, employee) = ids(actor);
    sqlx::query(&format!("{VISIBLE} AND t.id=$3"))
        .bind(human)
        .bind(employee)
        .bind(id.into_uuid())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .map(decode)
        .ok_or(TaskError::NotFound)
}

pub(super) async fn record(
    tx: &mut Tx<'_>,
    actor: Participant,
    id: TaskId,
    action: &str,
    note: &str,
) -> StoreResult<()> {
    let (human, employee) = ids(actor);
    sqlx::query(
        "INSERT INTO task_events(task_id,version,actor_human,actor_employment,action,note,snapshot)
        SELECT id,version,$2,$3,$4,$5,to_jsonb(t) FROM tasks t WHERE id=$1",
    )
    .bind(id.into_uuid())
    .bind(human)
    .bind(employee)
    .bind(action)
    .bind(note)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

async fn authorize_candidate(
    tx: &mut Tx<'_>,
    reviewer: Participant,
    candidate: EmploymentId,
    parent: Option<TaskId>,
) -> Result<()> {
    if let Participant::Employee(manager) = reviewer {
        sqlx::query("SELECT id FROM employments WHERE id=$1 AND id IN (SELECT task_recipients($3,$2)) AND status='active' FOR SHARE")
            .bind(candidate.into_uuid()).bind(manager.into_uuid()).bind(parent.map(TaskId::into_uuid)).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(TaskError::Forbidden)?;
        Ok(())
    } else {
        authorize(tx, Participant::Employee(candidate)).await
    }
}

pub(super) async fn validate_scope(
    tx: &mut Tx<'_>,
    brief: &ResolvedBrief,
    objective: &str,
    criteria: &str,
) -> Result<()> {
    // Check against every excluded original, including fragments that were
    // already omitted several levels above this task. Never expose them to the caller.
    let doc: sqlx::types::Json<Requirement> =
        sqlx::query_scalar("SELECT document FROM requirement_versions WHERE id=$1 AND version=$2")
            .bind(brief.source.id)
            .bind(brief.source.version)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
    brief
        .validate_scope(objective, criteria, &doc.fragments)
        .map_err(|_| TaskError::Invalid)
}

pub(super) async fn check_resources(
    tx: &mut Tx<'_>,
    brief: &ResolvedBrief,
    project: Option<Uuid>,
    employee: EmploymentId,
) -> Result<()> {
    let refs: Vec<_> = brief
        .spec_refs
        .iter()
        .filter(|r| r.kind == "project_material")
        .collect();
    if refs.is_empty() {
        return Ok(());
    }
    let ids = refs
        .iter()
        .map(|r| Uuid::parse_str(&r.id).map_err(|_| TaskError::Invalid))
        .collect::<Result<Vec<_>>>()?;
    if !ai_company_application::material::valid_ids(&ids) {
        return Err(TaskError::Invalid);
    }
    let rows = sqlx::query(
        "SELECT f.id,f.sha256,jsonb_array_length(f.previews) images,length(f.excerpt) chars
        FROM meeting_materials f JOIN project_readers r ON r.material_id=f.id
        WHERE r.project_id=$1 AND r.employee=$2 AND f.id=ANY($3)",
    )
    .bind(project)
    .bind(employee.into_uuid())
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    if rows.len() != ids.len() {
        return Err(TaskError::Forbidden);
    }
    if rows
        .iter()
        .map(|r| r.get::<i32, _>("images") as usize)
        .sum::<usize>()
        > ai_company_application::material::MAX_IMAGES
        || rows
            .iter()
            .map(|r| r.get::<i32, _>("chars") as usize)
            .sum::<usize>()
            > ai_company_application::material::MAX_TEXT
        || refs.iter().zip(ids).any(|(reference, id)| {
            !rows.iter().any(|r| {
                r.get::<Uuid, _>("id") == id
                    && reference
                        .sha256
                        .as_deref()
                        .is_none_or(|sha| sha == r.get::<&str, _>("sha256"))
            })
        })
    {
        return Err(TaskError::Invalid);
    }
    Ok(())
}

pub(super) async fn insert_proposal(
    id: TaskId,
    tx: &mut Tx<'_>,
    actor: Participant,
    p: Proposal,
    mut brief: Option<ResolvedBrief>,
    autonomous: bool,
) -> Result<Task> {
    let (human, _) = ids(actor);
    let parent = p.parent.map(TaskId::into_uuid);
    let source = brief.as_ref().map(|b| b.source.id);
    let project:Option<Uuid>=sqlx::query_scalar("SELECT p.id FROM projects p WHERE p.id=CASE
        WHEN $1::uuid IS NULL THEN $2 ELSE (SELECT project_id FROM tasks WHERE id=$1) END FOR SHARE")
        .bind(parent).bind(source).fetch_optional(&mut **tx).await.map_err(db_error)?;
    if let Some(pid) = project {
        if source != Some(pid) {
            return Err(TaskError::Invalid);
        }
        if let Some(work) = parent {
            // A formal order starts an independent department team. No employee
            // joins the commissioning manager's roster, even temporarily.
            let added = sqlx::query_scalar::<_,Uuid>(
                "INSERT INTO project_members(project_id,employee,status,commission)
                 SELECT $1,c.recipient,'active',$2 FROM department_commissions c
                 JOIN tasks t ON t.id=$2 AND t.assignee=c.supervisor AND t.project_id=c.project_id
                 WHERE c.project_id=$1 AND c.supervisor=$3 AND c.recipient=$4
                 ON CONFLICT DO NOTHING RETURNING department_id")
                .bind(pid).bind(work).bind(ids(actor).1).bind(p.candidate.into_uuid())
                .fetch_optional(&mut **tx).await.map_err(db_error)?;
            if let Some(department) = added {
                sqlx::query("INSERT INTO audit_records(actor_type,action,target_type,target_id,after)
                    VALUES('system','project.commission','project',$1,
                    jsonb_build_object('task',$2::uuid,'department',$3::uuid,'lead',$4::uuid))")
                    .bind(pid).bind(work).bind(department).bind(p.candidate.into_uuid())
                    .execute(&mut **tx).await.map_err(db_error)?;
            }
        } else if !sqlx::query_scalar::<_,bool>(
            "SELECT EXISTS(SELECT FROM projects p JOIN active_project_members m ON p.id=m.project_id
            WHERE p.id=$1 AND p.lead=$2 AND m.employee=p.lead AND p.owner_id=$3)")
            .bind(pid).bind(p.candidate.into_uuid()).bind(human)
            .fetch_one(&mut **tx).await.map_err(db_error)? {
            return Err(TaskError::Forbidden);
        }
    }
    authorize_candidate(tx, actor, p.candidate, p.parent).await?;
    if let Some(b) = brief.as_mut() {
        if parent.is_some() && project.is_some() {
            // A parent can pin references, but cannot grant its own private access
            // to an employee. Remove even the labels of non-readable revisions.
            let allowed: Vec<Uuid> = sqlx::query_scalar(
                "SELECT material_id FROM project_readers
                  WHERE project_id=$1 AND employee=$2",
            )
            .bind(project)
            .bind(p.candidate.into_uuid())
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
            b.spec_refs.retain(|r| {
                r.kind != "project_material"
                    || r.id.parse::<Uuid>().is_ok_and(|id| allowed.contains(&id))
            });
        }
        check_resources(tx, b, project, p.candidate).await?;
    }
    sqlx::query(
        "INSERT INTO tasks(id,parent_id,human_reviewer,objective,criteria,candidate,brief,state,version,autonomous,project_id)
            VALUES($1,$2,$3,$4,$5,$6,$7,'proposed',1,COALESCE((SELECT autonomous FROM tasks WHERE id=$2),$8),$9)",
    )
    .bind(id.into_uuid())
    .bind(parent)
    .bind(human)
    .bind(p.objective)
    .bind(p.criteria)
    .bind(p.candidate.into_uuid()).bind(brief.map(sqlx::types::Json)).bind(autonomous).bind(project)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    if !p.dependencies.is_empty() {
        let deps: Vec<_> = p.dependencies.iter().map(|d| d.into_uuid()).collect();
        let result = sqlx::query(
            "INSERT INTO task_dependencies(task_id,prerequisite)
                SELECT $1,id FROM tasks WHERE parent_id=$2 AND id=ANY($3)",
        )
        .bind(id.into_uuid())
        .bind(parent)
        .bind(&deps)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
        if result.rows_affected() != deps.len() as u64 {
            return Err(TaskError::Invalid);
        }
    }
    record(tx, actor, id, "propose", "").await?;
    let task = visible(tx, actor, id).await?;
    Ok(task)
}

pub(super) async fn load_brief(tx: &mut Tx<'_>, id: Uuid) -> StoreResult<Option<ResolvedBrief>> {
    let row: Option<sqlx::types::Json<ResolvedBrief>> =
        sqlx::query_scalar("SELECT brief FROM tasks WHERE id=$1")
            .bind(id)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
    Ok(row.map(|b| b.0))
}

#[async_trait]
impl TaskStore for Database {
    async fn publish_requirement(
        &self,
        actor: Participant,
        source: Source,
        requirement: Requirement,
    ) -> Result<()> {
        let Participant::Human(owner) = actor else {
            return Err(TaskError::Forbidden);
        };
        if source.version <= 0 || !requirement.valid() {
            return Err(TaskError::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        let inserted=sqlx::query("INSERT INTO requirement_versions(id,version,owner_id,document)
            SELECT $1,$2,$3,$4 WHERE $2=1 OR EXISTS(SELECT 1 FROM requirement_versions WHERE id=$1 AND version=$2-1 AND owner_id=$3)
            ON CONFLICT DO NOTHING")
            .bind(source.id).bind(source.version).bind(owner.into_uuid()).bind(sqlx::types::Json(&requirement))
            .execute(&mut *tx).await.map_err(db_error)?;
        if inserted.rows_affected() == 0 {
            let same:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM requirement_versions WHERE id=$1 AND version=$2 AND owner_id=$3 AND document=$4)")
                .bind(source.id).bind(source.version).bind(owner.into_uuid()).bind(sqlx::types::Json(&requirement))
                .fetch_one(&mut *tx).await.map_err(db_error)?;
            if !same {
                return Err(StoreError::StaleVersion.into());
            }
        }
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }

    async fn task_brief(&self, actor: Participant, id: TaskId) -> Result<Option<ResolvedBrief>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        visible(&mut tx, actor, id).await?;
        let brief = load_brief(&mut tx, id.into_uuid()).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(brief)
    }

    async fn propose(
        &self,
        actor: Participant,
        key: Option<&str>,
        p: Proposal,
        brief: Option<TaskBrief>,
        autonomous: bool,
    ) -> Result<Task> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        let (human, employee) = ids(actor);
        let id = TaskId::generate();
        if let Some(key) = key {
            let (kind, who) = match actor {
                Participant::Human(h) => ("human", h.into_uuid()),
                Participant::Employee(e) => ("employment", e.into_uuid()),
            };
            let mut payload = serde_json::json!([
                "task",
                p.parent.map(TaskId::into_uuid),
                p.candidate.into_uuid(),
                p.objective,
                p.criteria,
                p.dependencies
                    .iter()
                    .map(|d| d.into_uuid())
                    .collect::<Vec<_>>()
            ]);
            if let Some(b) = &brief {
                payload.as_array_mut().unwrap().push(serde_json::json!(b));
            }
            if autonomous {
                payload
                    .as_array_mut()
                    .unwrap()
                    .push(serde_json::json!({"autonomous":true}));
            }
            if let Some(existing) =
                crate::repository::reserve_tool(&mut tx, kind, who, key, payload, id.into_uuid())
                    .await?
            {
                return visible(&mut tx, actor, TaskId::from_uuid(existing)).await;
            }
        }
        if let Some(parent) = p.parent {
            let parent_row=sqlx::query("SELECT pending_kickoff FROM tasks WHERE id=$1 AND assignee=$2 AND state IN ('working','blocked') FOR UPDATE")
                .bind(parent.into_uuid()).bind(employee).fetch_optional(&mut *tx).await.map_err(db_error)?
                .ok_or(TaskError::Forbidden)?;
            if parent_row
                .get::<Option<&str>, _>("pending_kickoff")
                .is_some()
            {
                return Err(TaskError::KickoffRequired);
            }
        } else if human.is_none() {
            return Err(TaskError::Forbidden);
        }
        let resolved = if let Some(parent) = p.parent {
            let base = load_brief(&mut tx, parent.into_uuid()).await?;
            child_brief(base.as_ref(), brief.as_ref()).map_err(|_| TaskError::Invalid)?
        } else if let Some(b) = brief {
            let source = b.source.as_ref().ok_or(TaskError::Invalid)?;
            let doc:sqlx::types::Json<Requirement>=sqlx::query_scalar("SELECT document FROM requirement_versions WHERE id=$1 AND version=$2 AND owner_id=$3")
                .bind(source.id).bind(source.version).bind(human).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(TaskError::NotFound)?;
            Some(
                b.resolve(source, &doc.fragments)
                    .map_err(|_| TaskError::Invalid)?,
            )
        } else {
            None
        };
        if let Some(b) = &resolved {
            validate_scope(&mut tx, b, &p.objective, &p.criteria).await?;
        }
        let parent = p.parent;
        let task = insert_proposal(id, &mut tx, actor, p, resolved, autonomous).await?;
        if let Some(parent) = parent {
            let invalidate:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM tasks t JOIN runtime_jobs j ON j.task_id=t.id
                WHERE t.id=$1 AND t.project_id IS NOT NULL AND t.version=j.task_version AND j.purpose IN ('plan','integrate','execute'))")
                .bind(parent.into_uuid()).fetch_one(&mut *tx).await.map_err(db_error)?;
            if invalidate {
                sqlx::query("UPDATE tasks SET version=version+1 WHERE id=$1")
                    .bind(parent.into_uuid())
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
                record(
                    &mut tx,
                    actor,
                    parent,
                    "append_task",
                    &id.into_uuid().to_string(),
                )
                .await?;
            }
        }
        tx.commit().await.map_err(db_error)?;
        Ok(task)
    }

    async fn change(
        &self,
        actor: Participant,
        id: TaskId,
        expected: i32,
        action: Action,
        outputs: ai_company_application::delivery::Outputs,
        verification: Option<ai_company_application::delivery::Verification>,
    ) -> Result<Task> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        // Lock from parent to child. A transfer changes the reviewer of direct children.
        let original = visible(&mut tx, actor, id).await?;
        for key in original.parent.into_iter().chain([id]) {
            sqlx::query("SELECT id FROM tasks WHERE id=$1 FOR UPDATE")
                .bind(key.into_uuid())
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        }
        let mut task = visible(&mut tx, actor, id).await?;
        if task.version != expected {
            return Err(StoreError::StaleVersion.into());
        }
        let unfinished = if matches!(action, Action::Submit(_)) {
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE state<>'completed'
                AND (parent_id=$1 OR id IN (SELECT prerequisite FROM task_dependencies WHERE task_id=$1)))")
                .bind(id.into_uuid()).fetch_one(&mut *tx).await.map_err(db_error)?
        } else {
            false
        };
        if let Action::Revise {
            objective,
            criteria,
            ..
        } = &action
        {
            if let Some(b) = load_brief(&mut tx, id.into_uuid()).await? {
                validate_scope(&mut tx, &b, objective, criteria).await?;
            }
        }
        let revise = matches!(action, Action::Revise { .. });
        let submitting = matches!(action, Action::Submit(_));
        let (event, note) = task.apply(actor, action, unfinished)?;
        if (!submitting && (!outputs.is_empty() || verification.is_some()))
            || verification.as_ref().is_some_and(|v| !v.valid())
        {
            return Err(TaskError::Invalid);
        }
        if submitting {
            crate::delivery::validate_submission(&mut tx, id.into_uuid(), &outputs).await?;
            // A late handoff may race the scheduler between reading a finished
            // job and locking its task. Never publish that older decision.
            let stale: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM runtime_jobs j JOIN live_handoffs h ON h.target=j.task_id
                 WHERE j.task_id=$1 AND j.task_version=$2 AND j.state='done'
                   AND j.purpose IN ('execute','integrate') AND h.required_versions IS NOT NULL
                   AND NOT coalesce(j.handoff_versions,'{}') @> h.required_versions)",
            )
            .bind(id.into_uuid()).bind(expected).fetch_one(&mut *tx).await.map_err(db_error)?;
            if stale {
                return Err(StoreError::StaleVersion.into());
            }
        }
        if let Some(next) = task
            .candidate
            .filter(|c| revise || Some(*c) != original.candidate)
        {
            let in_scope:bool=sqlx::query_scalar("SELECT t.project_id IS NULL OR EXISTS(
                SELECT FROM active_project_members m JOIN projects p ON p.id=m.project_id
                WHERE m.project_id=t.project_id AND m.employee=$2 AND m.department_id=t.project_department_id
                  AND m.support_until IS NULL AND (t.parent_id IS NOT NULL OR p.lead=m.employee))
                FROM tasks t WHERE t.id=$1")
                .bind(id.into_uuid()).bind(next.into_uuid()).fetch_one(&mut *tx).await.map_err(db_error)?;
            if !in_scope {
                return Err(TaskError::Forbidden);
            }
            authorize_candidate(&mut tx, task.reviewer, next, task.parent).await?;
            if let Some(b) = load_brief(&mut tx, id.into_uuid()).await? {
                check_resources(&mut tx, &b, Some(b.source.id), next).await?;
            }
        }
        if task.assignee != original.assignee {
            if let Some(next) = task.assignee {
                authorize_candidate(&mut tx, task.reviewer, next, task.parent).await?;
                if let Some(b) = load_brief(&mut tx, id.into_uuid()).await? {
                    check_resources(&mut tx, &b, Some(b.source.id), next).await?;
                }
            }
            let conflict: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM tasks
                WHERE parent_id=$1 AND state<>'completed' AND $2 IN (assignee,candidate))",
            )
            .bind(id.into_uuid())
            .bind(task.assignee.map(EmploymentId::into_uuid))
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
            if conflict {
                return Err(TaskError::Invalid);
            }
            let (leader, reports): (bool, bool) = sqlx::query_as(
                "SELECT
                EXISTS(SELECT 1 FROM departments WHERE leader_employment_id=$1 AND status='active'),
                task_manager($2,$1)",
            )
            .bind(task.assignee.map(EmploymentId::into_uuid))
            .bind(id.into_uuid())
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
            let local_team: bool = sqlx::query_scalar(
                "SELECT project_id IS NULL OR EXISTS(
                SELECT FROM task_reports($1,$2)) FROM tasks WHERE id=$1",
            )
            .bind(id.into_uuid())
            .bind(task.assignee.map(EmploymentId::into_uuid))
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
            task.pending_kickoff = if local_team {
                Kickoff::required(leader, reports)
            } else {
                None
            };
        }
        sqlx::query(
            "UPDATE tasks SET objective=$2,criteria=$3,candidate=$4,assignee=$5,state=$6,
            delivery=$7,version=$8,pending_objective=$9,pending_criteria=$10,pending_kickoff=$11 WHERE id=$1",
        )
        .bind(id.into_uuid())
        .bind(&task.objective)
        .bind(&task.criteria)
        .bind(task.candidate.map(EmploymentId::into_uuid))
        .bind(task.assignee.map(EmploymentId::into_uuid))
        .bind(task.state.name())
        .bind(&task.delivery)
        .bind(task.version)
        .bind(task.amendment.as_ref().map(|a| &a.objective))
        .bind(task.amendment.as_ref().map(|a| &a.criteria))
        .bind(task.pending_kickoff.map(Kickoff::name))
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        record(&mut tx, actor, id, event, &note).await?;
        if event == "kickoff_minutes" {
            sqlx::query(
                "UPDATE meetings SET ends_at=clock_timestamp()
                WHERE task_id=$1 AND task_version=$2 AND NOT cancelled
                AND starts_at<clock_timestamp() AND ends_at>clock_timestamp()",
            )
            .bind(id.into_uuid())
            .bind(expected)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        }
        // An owner-hosted opening covers the root kickoff only when this exact
        // requirement and all current participants have completed speaking turns.
        if event == "accept"
            && expected == 1
            && task.parent.is_none()
            && task.pending_kickoff.is_some()
        {
            let minutes:Option<String>=sqlx::query_scalar(r#"
                WITH team AS (
                    SELECT e.id,a.name,t.brief->'source'->>'id' AS source FROM tasks t
                    JOIN employments e ON e.status='active' AND (e.id=t.assignee OR e.id IN (SELECT task_reports(t.id,t.assignee)))
                    JOIN agents a ON a.id=e.agent_id
                    WHERE t.id=$1 AND t.autonomous AND t.brief->'source'->>'version'='1'
                ), turns AS (
                    SELECT team.id,team.name,j.progress,j.updated_at FROM team
                    LEFT JOIN runtime_jobs j ON j.employment_id=team.id AND j.purpose='meeting'
                        AND j.state='done' AND j.meeting_id IS NULL
                        AND CASE WHEN j.prompt IS JSON OBJECT THEN j.prompt::json->>'opening' END = team.source
                )
                SELECT CASE WHEN count(DISTINCT id)>1 AND count(*)=count(progress)
                       THEN string_agg(name || ' ' || progress,E'\n' ORDER BY updated_at) END
                FROM turns"#)
                .bind(id.into_uuid()).fetch_one(&mut *tx).await.map_err(db_error)?;
            if let Some(minutes) = minutes {
                let (action, note) = task.apply(actor, Action::RecordKickoff(minutes), false)?;
                sqlx::query("UPDATE tasks SET pending_kickoff=NULL,version=$2 WHERE id=$1")
                    .bind(id.into_uuid())
                    .bind(task.version)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
                record(&mut tx, actor, id, action, &note).await?;
            }
        }
        if submitting {
            let snapshots = self
                .freeze_outputs(&mut tx, id.into_uuid(), &outputs)
                .await?;
            use sha2::{Digest, Sha256};
            let bytes = serde_json::to_vec(&outputs).map_err(|_| TaskError::Invalid)?;
            sqlx::query(
                "INSERT INTO task_submissions(task_id,version,outputs,sha256,snapshots,handoff_versions)
                 VALUES($1,$2,$3,$4,$5,(SELECT handoff_versions FROM runtime_jobs
                    WHERE task_id=$1 AND task_version=$2-1 AND purpose IN ('execute','integrate')
                       AND state='done' ORDER BY updated_at DESC LIMIT 1))",
            )
            .bind(id.into_uuid())
            .bind(task.version)
            .bind(sqlx::types::Json(outputs))
            .bind(hex::encode(Sha256::digest(bytes)))
            .bind(snapshots)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
            if let Some(report) = verification {
                let (_, employee) = ids(actor);
                sqlx::query("INSERT INTO delivery_checks(task_id,version,employee,report) VALUES($1,$2,$3,$4)")
                .bind(id.into_uuid()).bind(task.version).bind(employee).bind(sqlx::types::Json(report))
                .execute(&mut *tx).await.map_err(db_error)?;
            }
        }
        tx.commit().await.map_err(db_error)?;
        Ok(task)
    }

    async fn tasks(&self, actor: Participant) -> Result<Vec<Task>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        let (h, e) = ids(actor);
        let rows = sqlx::query(&format!("{VISIBLE} ORDER BY t.id"))
            .bind(h)
            .bind(e)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(rows.into_iter().map(decode).collect())
    }

    async fn history(&self, actor: Participant, id: TaskId) -> Result<Vec<Event>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        let (h, e) = ids(actor);
        let rows = sqlx::query(&format!(
            "SELECT ev.* FROM task_events ev JOIN ({VISIBLE}) v ON ev.task_id=v.id
            WHERE ev.task_id=$3 ORDER BY ev.version"
        ))
        .bind(h)
        .bind(e)
        .bind(id.into_uuid())
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        if rows.is_empty() {
            return Err(TaskError::NotFound);
        }
        tx.commit().await.map_err(db_error)?;
        Ok(rows
            .into_iter()
            .map(|row| Event {
                actor: participant(row.get("actor_human"), row.get("actor_employment")),
                version: row.get("version"),
                action: row.get("action"),
                note: row.get("note"),
                snapshot: row.get("snapshot"),
                occurred_at: row.get("occurred_at"),
            })
            .collect())
    }
}
