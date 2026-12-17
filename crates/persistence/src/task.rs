use crate::{repository::db_error, Database};
use ai_company_application::{
    ports::StoreError,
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

async fn authorize(tx: &mut Tx<'_>, actor: Participant) -> Result<()> {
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
    WHERE (t.human_reviewer=$1 OR $2 IN (t.assignee,t.candidate,p.assignee))";

async fn visible(tx: &mut Tx<'_>, actor: Participant, id: TaskId) -> Result<Task> {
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

async fn record(
    tx: &mut Tx<'_>,
    actor: Participant,
    id: TaskId,
    action: &str,
    note: &str,
) -> Result<()> {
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

pub(super) async fn insert_proposal(
    tx: &mut Tx<'_>,
    actor: Participant,
    p: Proposal,
) -> Result<Task> {
    let (human, _) = ids(actor);
    authorize(tx, Participant::Employee(p.candidate)).await?;
    let id = TaskId::generate();
    let parent = p.parent.map(TaskId::into_uuid);
    sqlx::query(
        "INSERT INTO tasks(id,parent_id,human_reviewer,objective,criteria,candidate,state,version)
            VALUES($1,$2,$3,$4,$5,$6,'proposed',1)",
    )
    .bind(id.into_uuid())
    .bind(parent)
    .bind(human)
    .bind(p.objective)
    .bind(p.criteria)
    .bind(p.candidate.into_uuid())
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

#[async_trait]
impl TaskStore for Database {
    async fn propose(&self, actor: Participant, p: Proposal) -> Result<Task> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        let (human, employee) = ids(actor);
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
        let task = insert_proposal(&mut tx, actor, p).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(task)
    }

    async fn change(
        &self,
        actor: Participant,
        id: TaskId,
        expected: i32,
        action: Action,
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
        let (event, note) = task.apply(actor, action, unfinished)?;
        if let Some(next) = task.candidate.filter(|c| Some(*c) != original.candidate) {
            authorize(&mut tx, Participant::Employee(next)).await?;
        }
        if task.assignee != original.assignee {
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
            let (leader,reports):(bool,bool)=sqlx::query_as("SELECT
                EXISTS(SELECT 1 FROM departments WHERE leader_employment_id=$1 AND status='active'),
                EXISTS(SELECT 1 FROM employments WHERE manager_employment_id=$1 AND status='active')")
                .bind(task.assignee.map(EmploymentId::into_uuid)).fetch_one(&mut *tx).await.map_err(db_error)?;
            task.pending_kickoff = Kickoff::required(leader, reports);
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
