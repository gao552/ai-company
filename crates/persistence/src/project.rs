use crate::{material::principal, repository::db_error, Database};
use ai_company_application::{
    employee::{EmployeeToolError as Error, Result},
    project::{Change, NewProject, ProjectStore, Publication},
};
use ai_company_domain::{task::Participant, HumanId};
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

pub(super) async fn audit(
    tx: &mut Tx<'_>,
    actor: Participant,
    id: Uuid,
    action: &str,
    data: Value,
) -> Result<()> {
    let (owner, employee) = match actor {
        Participant::Human(h) => (Some(h.into_uuid()), None),
        Participant::Employee(e) => (None, Some(e.into_uuid())),
    };
    sqlx::query("INSERT INTO audit_records(actor_type,actor_human_id,actor_agent_id,action,target_type,target_id,after)
        VALUES(CASE WHEN $1::uuid IS NULL THEN 'agent' ELSE 'human' END,$1,
         (SELECT agent_id FROM employments WHERE id=$2),$3,'project',$4,$5)")
        .bind(owner).bind(employee).bind(action).bind(id).bind(data).execute(&mut **tx).await.map_err(db_error)?;
    Ok(())
}

pub(super) async fn lock_project(tx: &mut Tx<'_>, id: Uuid) -> Result<Uuid> {
    sqlx::query_scalar("SELECT lead FROM projects WHERE id=$1 AND archived_at IS NULL FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(Error::NotFound)
}

async fn active(tx: &mut Tx<'_>, id: Uuid, employee: Uuid) -> Result<bool> {
    sqlx::query_scalar("SELECT EXISTS(SELECT FROM active_project_members WHERE project_id=$1 AND employee=$2 AND support_until IS NULL)")
        .bind(id).bind(employee).fetch_one(&mut **tx).await.map_err(db_error).map_err(Into::into)
}

async fn validate_readers(tx: &mut Tx<'_>, id: Uuid, readers: Option<&[Uuid]>) -> Result<()> {
    if let Some(readers) = readers {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM active_project_members WHERE project_id=$1 AND employee=ANY($2)",
        )
        .bind(id)
        .bind(readers)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        if count != readers.len() as i64 {
            return Err(Error::Invalid);
        }
    }
    Ok(())
}

async fn close_invitation(tx: &mut Tx<'_>, plan: Uuid) -> Result<()> {
    sqlx::query(
        "WITH closed AS (UPDATE employee_plans SET outcome='done',closed_at=now()
        WHERE id=$1 AND closed_at IS NULL RETURNING job_id)
        UPDATE runtime_jobs SET state='done',progress='',updated_at=now()
        WHERE id IN (SELECT job_id FROM closed) AND state<>'done'",
    )
    .bind(plan)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    sqlx::query(
        "UPDATE runtime_jobs j SET state='ready',queue_position=DEFAULT,updated_at=now(),
        prompt=(j.prompt::jsonb-'waiting_invitation')::text,
        progress=CASE WHEN m.status='active' THEN '受邀同事已入组，请根据最新可派名单继续分工。'
                      ELSE '本次邀请未成行，请选择其他人选或按实际缺口申请补员。' END
        FROM project_members m JOIN tasks t ON t.project_id=m.project_id
        WHERE m.invitation=$1 AND j.task_id=t.id AND j.employment_id=m.reports_to
          AND j.purpose='plan' AND j.state='waiting'
          AND j.prompt::jsonb->>'waiting_invitation'=$1::uuid::text",
    )
    .bind(plan)
    .execute(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(())
}

pub(super) async fn change(
    tx: &mut Tx<'_>,
    actor: Participant,
    id: Uuid,
    op: Change,
) -> Result<()> {
    if !op.valid() {
        return Err(Error::Invalid);
    }
    let (owner, employee) = principal(tx, actor).await?;
    let lead = lock_project(tx, id).await?;
    let team = if let Some(who) = employee {
        sqlx::query_as::<_, (Uuid, bool)>(
            "SELECT department_id,reports_to IS NULL FROM active_project_members
             WHERE project_id=$1 AND employee=$2 AND support_until IS NULL",
        )
        .bind(id)
        .bind(who)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
    } else {
        None
    };
    let manages = owner.is_some() || team.is_some_and(|(_, is_lead)| is_lead);
    let event = json!({"change":op,"actor":employee});
    let invite = matches!(op, Change::Invite { .. });
    let accept = matches!(op, Change::Accept);
    match op {
        Change::Assign {
            employee: who,
            reports_to,
            support_minutes,
        }
        | Change::Invite {
            employee: who,
            reports_to,
            support_minutes,
        } => {
            let manager = reports_to.unwrap_or(employee.unwrap_or(lead));
            if (!invite && owner.is_none())
                || (!manages && employee != Some(manager))
                || who == manager
                || who == lead
                || !active(tx, id, manager).await?
            {
                return Err(Error::Forbidden);
            }
            let department: Uuid = sqlx::query_scalar(
                "SELECT e.department_id FROM employments e JOIN active_project_members m
                 ON m.department_id=e.department_id AND m.project_id=$2 AND m.employee=$3
                 WHERE e.id=$1 AND e.status='active' FOR SHARE OF e",
            )
            .bind(who)
            .bind(id)
            .bind(manager)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(Error::Forbidden)?;
            if owner.is_none() && team.map(|v| v.0) != Some(department) {
                return Err(Error::Forbidden);
            }
            let existing = sqlx::query(
                "SELECT status,invitation,support_until<=now() AS expired FROM project_members
                WHERE project_id=$1 AND employee=$2 FOR UPDATE",
            )
            .bind(id)
            .bind(who)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
            if let Some(r) = existing {
                if r.get::<&str, _>("status") != "left"
                    && !r.get::<Option<bool>, _>("expired").unwrap_or(false)
                {
                    return Err(Error::Conflict);
                }
                if let Some(old) = r.get::<Option<Uuid>, _>("invitation") {
                    close_invitation(tx, old).await?;
                }
            }
            let plan: Option<Uuid> = if invite {
                Some(sqlx::query_scalar("INSERT INTO employee_plans(employment_id,request_id,title,due_at,automatic)
                    SELECT $1,gen_random_uuid(),'项目邀请 · '||name,now(),true FROM projects WHERE id=$2 RETURNING id")
                    .bind(who).bind(id).fetch_one(&mut **tx).await.map_err(db_error)?)
            } else {
                None
            };
            sqlx::query("INSERT INTO project_members(project_id,employee,reports_to,status,support_until,invitation,joined_at)
                VALUES($1,$2,$3,$4,now()+$5::bigint*interval '1 minute',$6,CASE WHEN $6::uuid IS NULL THEN now() END)
                ON CONFLICT(project_id,employee) DO UPDATE SET reports_to=excluded.reports_to,status=excluded.status,
                department_id=excluded.department_id,commission=NULL,
                support_until=excluded.support_until,invitation=excluded.invitation,joined_at=excluded.joined_at")
                .bind(id).bind(who).bind(manager).bind(if invite{"invited"}else{"active"})
                .bind(support_minutes.map(i64::from)).bind(plan).execute(&mut **tx).await.map_err(db_error)?;
        }
        Change::Accept | Change::Decline => {
            let who = employee.ok_or(Error::Forbidden)?;
            let (plan, manager): (Uuid, Uuid) = sqlx::query_as(
                "SELECT invitation,reports_to FROM pending_project_invitations
                WHERE project_id=$1 AND employee=$2",
            )
            .bind(id)
            .bind(who)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(Error::Conflict)?;
            if accept && !active(tx, id, manager).await? {
                return Err(Error::Conflict);
            }
            sqlx::query("UPDATE project_members SET status=$3,joined_at=CASE WHEN $3='active' THEN now() END
                WHERE project_id=$1 AND employee=$2").bind(id).bind(who).bind(if accept{"active"}else{"left"})
                .execute(&mut **tx).await.map_err(db_error)?;
            close_invitation(tx, plan).await?;
        }
        Change::Leave | Change::Remove { .. } => {
            let who = if let Change::Remove { employee: who } = op {
                if !manages {
                    return Err(Error::Forbidden);
                }
                who
            } else {
                employee.ok_or(Error::Forbidden)?
            };
            let (dept, head): (Uuid,bool) = sqlx::query_as(
                "SELECT department_id,reports_to IS NULL FROM project_members WHERE project_id=$1 AND employee=$2")
                .bind(id).bind(who).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::NotFound)?;
            if owner.is_none() && employee != Some(who) && team.map(|v| v.0) != Some(dept) {
                return Err(Error::Forbidden);
            }
            if head {
                return Err(Error::Conflict);
            }
            // Transfer unfinished work and reassign subordinates before departure.
            let blocked:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM tasks WHERE project_id=$1
                AND state NOT IN ('completed','declined') AND $2 IN (candidate,assignee))
                OR EXISTS(SELECT FROM project_members WHERE project_id=$1 AND reports_to=$2
                  AND status<>'left' AND (support_until IS NULL OR support_until>now()))
                OR EXISTS(SELECT FROM meetings m JOIN tasks t ON t.id=m.task_id
                    WHERE t.project_id=$1 AND $2=ANY(m.participants) AND NOT m.cancelled AND m.ends_at>now())")
                .bind(id).bind(who).fetch_one(&mut **tx).await.map_err(db_error)?;
            if blocked {
                return Err(Error::Conflict);
            }
            let plan: Option<Uuid> = sqlx::query_scalar(
                "UPDATE project_members SET status='left'
                WHERE project_id=$1 AND employee=$2 AND status<>'left' RETURNING invitation",
            )
            .bind(id)
            .bind(who)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(Error::NotFound)?;
            if let Some(plan) = plan {
                close_invitation(tx, plan).await?;
            }
        }
        Change::Access {
            material,
            expected,
            audience,
        } => {
            use ai_company_application::project::Audience;
            let readers = match audience {
                Audience::Team => None,
                Audience::Named { employees } => Some(employees),
            };
            if let Some(who) = employee {
                if !active(tx, id, who).await? {
                    return Err(Error::Forbidden);
                }
            }
            validate_readers(tx, id, readers.as_deref()).await?;
            let previous = sqlx::query(
                "SELECT publisher,readers FROM project_library
                WHERE project_id=$1 AND material_id=$2 AND audience_version=$3 FOR UPDATE",
            )
            .bind(id)
            .bind(material)
            .bind(expected)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(Error::Conflict)?;
            if employee.is_some() && employee != previous.get::<Option<Uuid>, _>("publisher") {
                return Err(Error::Forbidden);
            }
            sqlx::query(
                "UPDATE project_library SET readers=$3,audience_version=audience_version+1
                WHERE project_id=$1 AND material_id=$2",
            )
            .bind(id)
            .bind(material)
            .bind(&readers)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
            // Keep active assignments readable. A conflicting change rolls back.
            let broken:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM task_materials m JOIN tasks t ON t.id=m.task_id
                CROSS JOIN LATERAL unnest(ARRAY[t.assignee,t.candidate]) a
                WHERE m.project_id=$1 AND m.material_id=$2 AND a IS NOT NULL AND t.state NOT IN ('completed','declined')
                AND NOT EXISTS(SELECT FROM project_readers r WHERE r.project_id=$1 AND r.material_id=$2 AND r.employee=a))")
                .bind(id).bind(material).fetch_one(&mut **tx).await.map_err(db_error)?;
            if broken {
                return Err(Error::Conflict);
            }
            return audit(tx,actor,id,"project.access",json!({"material":material,"previous":previous.get::<Option<Vec<Uuid>>,_>("readers"),
                "readers":readers,"version":expected+1})).await;
        }
        Change::Archive => {
            if owner.is_none() {
                return Err(Error::Forbidden);
            }
            sqlx::query("UPDATE projects SET archived_at=now() WHERE id=$1 AND NOT EXISTS(
                SELECT FROM tasks WHERE project_id=$1 AND state NOT IN ('completed','declined')) RETURNING id")
                .bind(id).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
            let plans: Vec<Uuid> = sqlx::query_scalar(
                "SELECT invitation FROM project_members WHERE project_id=$1 AND status='invited'",
            )
            .bind(id)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
            for plan in plans {
                close_invitation(tx, plan).await?;
            }
        }
    }
    audit(tx, actor, id, "project.membership", event).await
}

#[async_trait]
impl ProjectStore for Database {
    async fn operations(
        &self,
        owner: HumanId,
        id: Uuid,
        command: Option<ai_company_application::project::Operation>,
    ) -> Result<Value> {
        crate::operations::apply(self, owner, id, command).await
    }
    async fn iteration(
        &self,
        actor: Participant,
        id: Uuid,
        command: ai_company_application::project::Iteration,
    ) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let response = crate::iteration::apply(&mut tx, actor, id, command).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(response)
    }

    async fn create_project(&self, owner: HumanId, input: NewProject) -> Result<Uuid> {
        if !input.valid() {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        crate::employee::require_owner(&mut tx, owner).await?;
        let id = input.id;
        let ids: Vec<_> = std::iter::once(input.lead)
            .chain(input.members.iter().copied())
            .collect();
        let people = sqlx::query(
            "SELECT id FROM employments WHERE id=ANY($1) AND status='active'
              AND department_id=(SELECT department_id FROM employments WHERE id=$2) FOR SHARE",
        )
        .bind(&ids)
        .bind(input.lead)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_error)?;
        if people.len() != ids.len() {
            return Err(Error::Invalid);
        }
        sqlx::query("INSERT INTO projects(id,owner_id,name,lead)
            SELECT $1,$2,$3,$4 WHERE NOT EXISTS(SELECT FROM tasks WHERE brief->'source'->>'id'=$1::uuid::text)
            ON CONFLICT DO NOTHING RETURNING id")
            .bind(id).bind(owner.into_uuid()).bind(input.name.trim()).bind(input.lead)
            .fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
        sqlx::query(
            "INSERT INTO project_members(project_id,employee,status) VALUES($1,$2,'active')",
        )
        .bind(id)
        .bind(input.lead)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        sqlx::query(
            "INSERT INTO project_members(project_id,employee,reports_to,status)
            SELECT $1,e,$2,'active' FROM unnest($3::uuid[]) e",
        )
        .bind(id)
        .bind(input.lead)
        .bind(&input.members)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        audit(
            &mut tx,
            Participant::Human(owner),
            id,
            "project.create",
            json!(input),
        )
        .await?;
        tx.commit().await.map_err(db_error)?;
        Ok(id)
    }

    async fn change_project(&self, actor: Participant, id: Uuid, op: Change) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        change(&mut tx, actor, id, op).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }

    async fn projects(&self, actor: Participant) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (owner, employee) = principal(&mut tx, actor).await?;
        let rows=sqlx::query_scalar("SELECT coalesce(jsonb_agg(jsonb_build_object('id',p.id,'name',p.name,
            'updates',coalesce((SELECT jsonb_agg(to_jsonb(u)-'employee' ORDER BY u.created_at DESC)
             FROM project_updates u WHERE u.employee=$2 AND u.project_id=p.id),'[]'),
             'lead',p.lead,'archived',p.archived_at IS NOT NULL,'invited',i.employee IS NOT NULL,
            'support_until',coalesce(m.support_until,i.support_until),'reports_to',coalesce(m.reports_to,i.reports_to))
            ORDER BY p.created_at),'[]') FROM projects p
            LEFT JOIN active_project_members m ON m.project_id=p.id AND m.employee=$2
            LEFT JOIN pending_project_invitations i ON i.project_id=p.id AND i.employee=$2
            WHERE p.owner_id=$1 OR m.employee IS NOT NULL OR i.employee IS NOT NULL")
            .bind(owner).bind(employee).fetch_one(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(rows)
    }

    async fn project(&self, actor: Participant, id: Uuid) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (owner, employee) = principal(&mut tx, actor).await?;
        let result=sqlx::query_scalar("SELECT jsonb_build_object('id',p.id,'name',p.name,'lead',p.lead,
            'archived',p.archived_at IS NOT NULL,
            'selected_stage',p.selected_stage,
            'workspaces',coalesce((SELECT jsonb_agg(jsonb_build_object('department',n.name,'department_dir',d.segment,
             'group_lead',f.group_lead,'group_dir',CASE WHEN f.group_lead IS NOT NULL THEN f.segment END)
             ORDER BY n.name,f.group_lead NULLS FIRST) FROM project_folders f
             JOIN project_folders d ON d.project_id=f.project_id AND d.department_id=f.department_id AND d.group_lead IS NULL
             JOIN departments n ON n.id=f.department_id WHERE f.project_id=p.id AND (p.owner_id=$1 OR EXISTS(
               SELECT FROM employee_folders me WHERE me.project_id=f.project_id AND me.employee=$2
               AND me.department_dir=d.segment AND (f.group_lead IS NULL OR f.segment=me.group_dir)))),'[]'),
            'stages',coalesce((SELECT jsonb_agg(jsonb_build_object('id',t.id,'title',t.objective,
              'revision',t.brief->'source'->'version','version',t.version,'state',t.state,'base',t.base_stage,
              'digest',s.sha256,'submitted_version',s.version) ORDER BY (t.brief->'source'->>'version')::integer)
              FROM tasks t LEFT JOIN latest_submission s ON s.task_id=t.id
              WHERE t.project_id=p.id AND t.parent_id IS NULL AND (p.owner_id=$1 OR p.lead=$2)),'[]'),
            'issues',coalesce((SELECT jsonb_agg(to_jsonb(i)||jsonb_build_object('responsible',coalesce(t.assignee,t.candidate))
              ORDER BY i.created_at) FROM project_issues i JOIN tasks t ON t.id=i.task_id
              LEFT JOIN tasks parent ON parent.id=t.parent_id WHERE i.project_id=p.id AND
              (p.owner_id=$1 OR $2 IN (t.assignee,t.candidate,parent.assignee,i.reporter))),'[]'),
            'members',(SELECT coalesce(jsonb_agg(jsonb_build_object('employee',m.employee,'name',a.name,
              'department_id',m.department_id,'department',dept.name,'reports_to',m.reports_to,
              'status',CASE WHEN m.support_until<=now() THEN 'expired'
                  WHEN e.status<>'active' OR e.department_id<>m.department_id THEN 'inactive' ELSE m.status END,
              'support_until',m.support_until)
              ORDER BY dept.name,m.reports_to IS NOT NULL,m.joined_at,m.employee),'[]')
              FROM project_members m JOIN employments e ON e.id=m.employee JOIN departments dept ON dept.id=m.department_id
              JOIN agents a ON a.id=e.agent_id WHERE m.project_id=p.id AND m.status<>'left' AND
               (p.owner_id=$1 OR m.department_id=(SELECT department_id FROM employments WHERE id=$2))),
            'library',(SELECT coalesce(jsonb_agg(jsonb_build_object('id',d.material_id,'document',d.document,
              'title',d.title,'category',d.category,'revision',d.revision,'audience_version',d.audience_version,'publisher',d.publisher,'created',d.created_at,
              'readers',CASE WHEN p.owner_id=$1 OR d.publisher=$2 THEN d.readers END,'restricted',d.readers IS NOT NULL,
              'name',f.name,'size',octet_length(f.content),'sha256',f.sha256,'kind',f.kind,'chars',length(f.excerpt),
              'labels',ARRAY(SELECT frame->>'label' FROM jsonb_array_elements(f.previews) frame),
              'unread',$2::uuid IS NOT NULL AND d.publisher IS DISTINCT FROM $2 AND NOT EXISTS(
                SELECT FROM project_receipts r WHERE r.project_id=p.id AND r.material_id=f.id AND r.employee=$2))
              ORDER BY d.created_at DESC),'[]') FROM project_library d JOIN meeting_materials f ON f.id=d.material_id
              WHERE d.project_id=p.id AND (p.owner_id=$1 OR EXISTS(SELECT FROM project_readers r
                WHERE r.project_id=p.id AND r.employee=$2 AND r.material_id=f.id))))
            FROM projects p WHERE p.id=$3 AND (p.owner_id=$1 OR EXISTS(SELECT FROM active_project_members m
              WHERE m.project_id=p.id AND m.employee=$2))")
            .bind(owner).bind(employee).bind(id).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::NotFound)?;
        tx.commit().await.map_err(db_error)?;
        Ok(result)
    }

    async fn publish_material(
        &self,
        actor: Participant,
        id: Uuid,
        input: Publication,
    ) -> Result<Value> {
        if !input.valid() {
            return Err(Error::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (_, employee) = principal(&mut tx, actor).await?;
        lock_project(&mut tx, id).await?;
        if let Some(who) = employee {
            if !active(&mut tx, id, who).await? {
                return Err(Error::Forbidden);
            }
        }
        if !crate::material::can_share(&mut tx, employee, &[input.material]).await? {
            return Err(Error::Forbidden);
        }
        validate_readers(&mut tx, id, input.readers.as_deref()).await?;
        let doc = input.document.unwrap_or_else(Uuid::new_v4);
        let revision = input.expected.checked_add(1).ok_or(Error::Invalid)?;
        if input.document.is_some() {
            let (latest, author): (i32, Option<Uuid>) = sqlx::query_as(
                "SELECT revision,publisher FROM project_library
                WHERE project_id=$1 AND document=$2 ORDER BY revision DESC LIMIT 1",
            )
            .bind(id)
            .bind(doc)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .ok_or(Error::NotFound)?;
            if employee.is_some() && author != employee {
                return Err(Error::Forbidden);
            }
            if latest != input.expected {
                return Err(Error::Conflict);
            }
        }
        sqlx::query("INSERT INTO project_library(project_id,document,revision,title,category,material_id,publisher,readers)
            VALUES($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT DO NOTHING RETURNING revision")
            .bind(id).bind(doc).bind(revision).bind(input.title.trim()).bind(input.category.trim())
            .bind(input.material).bind(employee).bind(&input.readers)
            .fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::Conflict)?;
        let result = json!({"document":doc,"revision":revision,"material":input.material,"readers":input.readers});
        audit(&mut tx, actor, id, "project.publish", result.clone()).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(result)
    }

    async fn acknowledge_material(
        &self,
        actor: Participant,
        id: Uuid,
        material: Uuid,
    ) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (_, employee) = principal(&mut tx, actor).await?;
        sqlx::query("INSERT INTO project_receipts(project_id,material_id,employee)
            SELECT project_id,material_id,employee FROM project_readers WHERE project_id=$1 AND material_id=$2 AND employee=$3
            ON CONFLICT(project_id,material_id,employee) DO UPDATE SET seen_at=now() RETURNING employee")
            .bind(id).bind(material).bind(employee).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::NotFound)?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}

/// Resolve the lead and stage again at the checkpoint. A model cannot choose a
/// project or root task, nor widen its brief by selecting an unissued version.
pub(super) async fn read_goal_for_job(
    tx: &mut Tx<'_>,
    job: Uuid,
    actor: Uuid,
    task: Option<Uuid>,
    source: ai_company_application::action::GoalSource,
) -> ai_company_application::ports::StoreResult<Option<Value>> {
    use ai_company_application::{action::GoalSource, ports::StoreError};
    let project: Uuid = sqlx::query_scalar(
        "SELECT p.id FROM project_job_scope s
         JOIN projects p ON p.id=s.project_id AND p.lead=s.employee
         JOIN tasks root ON root.project_id=p.id AND root.assignee=s.employee
         WHERE s.job_id=$1 AND s.employee=$2 AND s.support_until IS NULL
           AND root.id=$3 AND root.parent_id IS NULL AND root.autonomous",
    )
    .bind(job)
    .bind(actor)
    .bind(task)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;

    if matches!(source, GoalSource::Opening) {
        // Only the owner's question from the lead's own completed opening.
        // In particular, don't replay the roster, opinions or attachments.
        return sqlx::query_scalar(
            "SELECT jsonb_build_object('topic',prompt::jsonb->>'topic')
             FROM runtime_jobs WHERE employment_id=$1 AND purpose='meeting' AND state='done'
               AND CASE WHEN prompt IS JSON OBJECT THEN prompt::jsonb->>'opening'=$2::text
                    AND prompt::jsonb->>'summarize'='true' ELSE false END
             ORDER BY updated_at,id LIMIT 1",
        )
        .bind(actor)
        .bind(project.to_string())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error);
    }

    // The latest published document may be a draft. Only use the current root
    // or a formal owner-issued root snapshot. Never read document.content here.
    let current = matches!(source, GoalSource::Current);
    let revision = match source {
        GoalSource::Revision(n) => Some(n),
        _ => None,
    };
    sqlx::query_scalar(
        "WITH selected AS (
           SELECT to_jsonb(t) AS data FROM tasks t WHERE $4 AND t.id=$3 AND t.project_id=$1
           UNION ALL
           (SELECT ev.snapshot FROM tasks t JOIN task_events ev ON ev.task_id=t.id
            WHERE NOT $4 AND t.project_id=$1 AND t.parent_id IS NULL
              AND t.assignee=$2 AND ev.actor_human=t.human_reviewer
              AND ev.action IN ('propose','requirement_changed')
              AND ($5::integer IS NULL OR (ev.snapshot#>>'{brief,source,version}')::integer=$5)
            ORDER BY ev.occurred_at,ev.task_id,ev.version LIMIT 1)
         )
         SELECT jsonb_build_object('stage',data->'id','revision',data#>'{brief,source,version}',
             'objective',data->'objective','criteria',data->'criteria',
             'inputs',data#>'{brief,inputs}','outputs',data#>'{brief,outputs}',
             'checks',data#>'{brief,checks}') FROM selected",
    )
    .bind(project)
    .bind(actor)
    .bind(task)
    .bind(current)
    .bind(revision)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)
}

pub(super) async fn read_for_job(
    tx: &mut Tx<'_>,
    job: Uuid,
    actor: Uuid,
    material: Uuid,
) -> ai_company_application::ports::StoreResult<bool> {
    use ai_company_application::material::{MAX_FILES, MAX_IMAGES, MAX_TEXT};
    let Some(pid): Option<Uuid> = sqlx::query_scalar(
        "SELECT r.project_id FROM project_job_scope j
        JOIN project_readers r ON r.project_id=j.project_id AND r.employee=j.employee
        WHERE j.job_id=$1 AND j.employee=$2 AND r.material_id=$3",
    )
    .bind(job)
    .bind(actor)
    .bind(material)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    else {
        return Ok(false);
    };
    let row = sqlx::query(
        "WITH required AS (SELECT material_id FROM job_materials WHERE job_id=$1 AND ordinal<>1000)
        SELECT count(*) n,sum(length(f.excerpt)) chars,sum(jsonb_array_length(f.previews)) images,
            EXISTS(SELECT FROM required WHERE material_id=$2) bound
        FROM meeting_materials f WHERE f.id=$2 OR f.id IN (SELECT material_id FROM required)",
    )
    .bind(job)
    .bind(material)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if row.get::<i64, _>("n") > MAX_FILES as i64
        || row.get::<i64, _>("chars") > MAX_TEXT as i64
        || row.get::<i64, _>("images") > MAX_IMAGES as i64
    {
        return Ok(false);
    }
    if !row.get::<bool, _>("bound") {
        sqlx::query(
            "INSERT INTO project_job_reads(job_id,project_id,material_id) VALUES($1,$2,$3)
            ON CONFLICT(job_id) DO UPDATE SET material_id=excluded.material_id",
        )
        .bind(job)
        .bind(pid)
        .bind(material)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    }
    sqlx::query("INSERT INTO project_receipts(project_id,material_id,employee) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
        .bind(pid).bind(material).bind(actor).execute(&mut **tx).await.map_err(db_error)?;
    Ok(true)
}
