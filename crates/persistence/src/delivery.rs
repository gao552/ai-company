use crate::{
    repository::db_error,
    task::{authorize, load_brief, record, visible},
    Database,
};
use ai_company_application::{
    delivery::{is_valid_output_value, matches_kind, Binding, DeliveryStore, FileDraft, Outputs},
    ports::{StoreError, StoreResult},
    task::{Result, TaskError},
};
use ai_company_domain::{
    identity::TaskId,
    task::{Participant, State, Task},
    EmploymentId,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;
type Tx<'a> = Transaction<'a, Postgres>;

pub(super) async fn validate_submission(
    tx: &mut Tx<'_>,
    id: Uuid,
    outputs: &Outputs,
) -> Result<()> {
    let forbidden: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM tasks t WHERE t.id=$1 AND t.autonomous
        AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=t.id)
        AND task_manager(t.id,t.assignee))",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    if forbidden {
        return Err(TaskError::Forbidden);
    }
    let brief = load_brief(tx, id).await?;
    for (key, v) in outputs {
        if !brief.as_ref().is_some_and(|b| b.outputs.contains(key)) || !is_valid_output_value(v) {
            return Err(TaskError::Invalid);
        }
    }
    let needed: Vec<(String, String)> = sqlx::query_as(
        "SELECT name,kind FROM delivery_contracts WHERE task_id=$1 AND direction='output' ",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    for (name, kind) in needed {
        if !outputs.get(&name).is_some_and(|v| matches_kind(v, &kind)) {
            return Err(TaskError::Invalid);
        }
    }
    if inputs(tx, id, "integrate").await?.is_none() {
        return Err(TaskError::Unfinished);
    }
    Ok(())
}

pub(super) async fn inputs(tx: &mut Tx<'_>, id: Uuid, phase: &str) -> StoreResult<Option<Value>> {
    sqlx::query_scalar("SELECT CASE WHEN count(*)=count(value) THEN COALESCE(jsonb_object_agg(input_name,value),'{}') END
        FROM effective_inputs WHERE target=$1 AND (required_at='execute'
           OR (required_at='delivery' AND ($2='integrate' OR value IS NOT NULL))
           OR (required_at='integrate' AND $2='integrate')
           OR (required_at='reference' AND value IS NOT NULL))")
        .bind(id).bind(phase).fetch_one(&mut **tx).await.map_err(db_error)
}

async fn identity(tx: &mut Tx<'_>, actor: EmploymentId) -> Result<(Uuid, Uuid, bool)> {
    sqlx::query_as(
        "SELECT e.agent_id,e.department_id,coalesce(d.leader_employment_id=e.id,false)
        FROM employments e JOIN departments d ON d.id=e.department_id
        WHERE e.id=$1 AND e.status='active' AND d.status='active' FOR SHARE OF e,d",
    )
    .bind(actor.into_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(TaskError::Forbidden)
}

pub(super) async fn insert_binding(
    tx: &mut Tx<'_>,
    actor: Participant,
    id: TaskId,
    b: Binding,
) -> StoreResult<()> {
    let key = id.into_uuid();
    sqlx::query("INSERT INTO task_bindings(target,input_name,source,output_name,kind,required_at) VALUES($1,$2,$3,$4,$5,$6)")
            .bind(key).bind(&b.input).bind(b.source).bind(&b.output).bind(&b.kind).bind(&b.required_at).execute(&mut **tx).await.map_err(db_error)?;
    sqlx::query("UPDATE tasks SET version=version+1 WHERE id=$1")
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    record(tx, actor, id, "bind_input", &json!(b).to_string()).await?;
    Ok(())
}

#[async_trait]
impl DeliveryStore for Database {
    async fn bind_input(&self, actor: Participant, id: TaskId, b: Binding) -> Result<Task> {
        b.validate()?;
        if b.source == id.into_uuid() {
            return Err(TaskError::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        // Sibling edges share the parent lock. Top-level edges share the company lock.
        let original = visible(&mut tx, actor, id).await?;
        if original.reviewer != actor {
            return Err(TaskError::Forbidden);
        }
        if let Some(parent) = original.parent {
            sqlx::query("SELECT id FROM tasks WHERE id=$1 FOR UPDATE")
                .bind(parent.into_uuid())
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        } else {
            sqlx::query("SELECT pg_advisory_xact_lock(749182541)")
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        }
        let key = id.into_uuid();
        sqlx::query("SELECT id FROM tasks WHERE id=$1 OR id=$2 ORDER BY id FOR UPDATE")
            .bind(key)
            .bind(b.source)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        let task = visible(&mut tx, actor, id).await?;
        let src = visible(&mut tx, actor, TaskId::from_uuid(b.source)).await?;
        if task.reviewer != actor || src.reviewer != actor || task.parent != src.parent {
            return Err(TaskError::Forbidden);
        }
        if task.version != b.expected {
            return Err(StoreError::StaleVersion.into());
        }
        if task.state != State::Proposed
            || load_brief(&mut tx, key).await?.is_none()
            || !load_brief(&mut tx, b.source)
                .await?
                .is_some_and(|s| s.outputs.contains(&b.output))
        {
            return Err(TaskError::Invalid);
        }
        let conflict:bool=sqlx::query_scalar("WITH RECURSIVE edges AS (
            SELECT target,source FROM task_bindings UNION ALL SELECT task_id,prerequisite FROM task_dependencies
        ), ancestors(id) AS (SELECT $1::uuid UNION SELECT e.source FROM edges e JOIN ancestors a ON a.id=e.target)
        SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=$2) OR EXISTS(SELECT 1 FROM task_bindings
            WHERE source=$1 AND output_name=$3 AND kind<>$4)")
            .bind(b.source).bind(key).bind(&b.output).bind(&b.kind).fetch_one(&mut *tx).await.map_err(db_error)?;
        if conflict {
            return Err(TaskError::Invalid);
        }
        if matches!(src.state, State::Submitted | State::Completed) {
            let val: Option<Value> = sqlx::query_scalar(
                "SELECT outputs->$2::text FROM latest_submission WHERE task_id=$1",
            )
            .bind(b.source)
            .bind(&b.output)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .flatten();
            if !val.is_some_and(|v| matches_kind(&v, &b.kind)) {
                return Err(TaskError::Invalid);
            }
        }
        insert_binding(&mut tx, actor, id, b).await?;
        let updated = visible(&mut tx, actor, id).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(updated)
    }

    async fn submission(
        &self,
        actor: Participant,
        id: TaskId,
        version: Option<i32>,
    ) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, actor).await?;
        let t = visible(&mut tx, actor, id).await?;
        if t.reviewer != actor && !matches!(actor,Participant::Employee(e) if Some(e)==t.assignee) {
            return Err(TaskError::Forbidden);
        }
        if version.is_none() && !matches!(t.state, State::Submitted | State::Completed) {
            return Err(TaskError::NotFound);
        }
        sqlx::query_scalar("SELECT to_jsonb(s) || jsonb_build_object('checks',submission_checks(s.task_id,s.version)) FROM task_submissions s WHERE task_id=$1 AND ($2::int IS NULL OR version=$2) ORDER BY version DESC LIMIT 1")
            .bind(id.into_uuid()).bind(version).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(TaskError::NotFound)
    }

    async fn task_inputs(&self, actor: EmploymentId, id: TaskId, phase: &str) -> Result<Value> {
        if !matches!(phase, "execute" | "integrate") {
            return Err(TaskError::Invalid);
        }
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        authorize(&mut tx, Participant::Employee(actor)).await?;
        let allowed:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE id=$1 AND assignee=$2 AND state='working' AND pending_kickoff IS NULL
            AND ($3='execute' OR NOT EXISTS(SELECT FROM tasks WHERE parent_id=$1 AND state<>'completed')) FOR SHARE)")
            .bind(id.into_uuid()).bind(actor.into_uuid()).bind(phase).fetch_one(&mut *tx).await.map_err(db_error)?;
        if !allowed {
            return Err(TaskError::Forbidden);
        }
        inputs(&mut tx, id.into_uuid(), phase)
            .await?
            .ok_or(TaskError::Unfinished)
    }

    async fn save_file(
        &self,
        actor: EmploymentId,
        id: Option<Uuid>,
        draft: FileDraft,
    ) -> Result<Value> {
        draft.validate()?;
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (agent, dept, leader) = identity(&mut tx, actor).await?;
        if draft.department_owned && !leader {
            return Err(TaskError::Forbidden);
        }
        let personal = (!draft.department_owned).then_some(agent);
        let department = draft.department_owned.then_some(dept);
        let shared = (draft.audience == "department").then_some(dept);
        let (key,version):(Uuid,i32)=match (id,draft.expected) {
            (None,None)=>sqlx::query_as("INSERT INTO workspace_files(agent_id,department_id,shared_department,audience,name,content)
                VALUES($1,$2,$3,$4,$5,$6) RETURNING id,version")
                .bind(personal).bind(department).bind(shared).bind(&draft.audience).bind(&draft.name).bind(&draft.content)
                .fetch_one(&mut *tx).await.map_err(db_error)?,
            (Some(key),Some(expected))=>{
                let current:i32=sqlx::query_scalar("SELECT version FROM workspace_files WHERE id=$1 AND (agent_id=$2 OR department_id=$3) FOR UPDATE")
                    .bind(key).bind(personal).bind(department).fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(TaskError::NotFound)?;
                if current!=expected{return Err(StoreError::StaleVersion.into());}
                sqlx::query_as("UPDATE workspace_files SET name=$2,content=$3,shared_department=$4,audience=$5,version=version+1 WHERE id=$1 RETURNING id,version")
                    .bind(key).bind(&draft.name).bind(&draft.content).bind(shared).bind(&draft.audience).fetch_one(&mut *tx).await.map_err(db_error)?
            },
            _=>return Err(TaskError::Invalid)
        };
        let detail = json!({"id":key,"version":version,"audience":draft.audience,"department_owned":draft.department_owned});
        sqlx::query("INSERT INTO audit_records(actor_type,actor_agent_id,action,target_type,target_id,after) VALUES('agent',$1,'file.saved','workspace_file',$2,$3)")
            .bind(agent).bind(key).bind(&detail).execute(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(detail)
    }
    async fn files(&self, actor: EmploymentId, id: Option<Uuid>) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let (agent, dept, _) = identity(&mut tx, actor).await?;
        let mut rows:Vec<Value>=sqlx::query_scalar("SELECT CASE WHEN $3::uuid IS NULL THEN to_jsonb(f)-'content' ELSE to_jsonb(f) END
            FROM workspace_files f WHERE (agent_id=$1 OR shared_department=$2 OR audience='company') AND ($3 IS NULL OR id=$3) ORDER BY id")
            .bind(agent).bind(dept).bind(id).fetch_all(&mut *tx).await.map_err(db_error)?;
        if id.is_some() {
            rows.pop().ok_or(TaskError::NotFound)
        } else {
            Ok(Value::Array(rows))
        }
    }
}
