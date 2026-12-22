//! A final review can also authorize unchanged delivery of the parent's outputs.
//! The employee supplies the summary only. Values always come from submissions.
use crate::{repository::db_error, Database};
use ai_company_application::{
    delivery::{matches_kind, summarize_rework_submission, Outputs},
    ports::StoreResult,
};
use ai_company_domain::{identity::TaskId, EmploymentId};
use serde_json::{json, Value};
use sqlx::{PgPool, Row};
use uuid::Uuid;

pub(super) struct Candidate {
    pub context: Value,
    outputs: Outputs,
}

// Called both before the last approval and after it, including on restart.
// Use immutable submission versions, not the task version bumped by approval.
pub(super) async fn candidate(
    pool: &PgPool,
    child: Uuid,
    actor: EmploymentId,
) -> StoreResult<Option<Candidate>> {
    let parent = sqlx::query(
        "SELECT p.id,p.version,p.objective,p.criteria,p.brief,
            (SELECT jsonb_object_agg(name,kind) FROM delivery_contracts
             WHERE task_id=p.id AND direction='output') AS kinds,
            (SELECT jsonb_object_agg(input_name,value) FROM input_values WHERE target=p.id) AS inputs
         FROM tasks c JOIN tasks p ON p.id=c.parent_id
         WHERE c.id=$1 AND p.assignee=$2 AND p.autonomous AND p.state='working'
           AND p.candidate IS NULL AND p.pending_objective IS NULL AND p.pending_kickoff IS NULL
           AND NOT EXISTS(SELECT FROM whole_assignments WHERE id=c.id)
           AND NOT EXISTS(SELECT FROM tasks sibling WHERE sibling.parent_id=p.id
               AND sibling.id<>c.id AND sibling.state<>'completed')
           AND NOT EXISTS(SELECT FROM task_events WHERE task_id=p.id AND action IN
               ('return','iterate','iteration_requested','accept_amendment'))
           AND NOT EXISTS(SELECT FROM input_values WHERE target=p.id AND
               (forwarded OR required_at<>'execute' OR value IS NULL))",
    )
    .bind(child)
    .bind(actor.into_uuid())
    .fetch_optional(pool)
    .await
    .map_err(db_error)?;
    let Some(parent) = parent else {
        return Ok(None);
    };
    let id: Uuid = parent.get("id");
    let brief: Value = parent.get("brief");
    let Some(keys) = brief["outputs"].as_array().filter(|keys| !keys.is_empty()) else {
        return Ok(None);
    };
    let kinds = parent.get::<Option<Value>, _>("kinds").unwrap_or_default();
    let rows = sqlx::query(
        "SELECT c.id,c.state,c.objective,c.delivery,s.version,s.sha256,s.outputs
         FROM tasks c LEFT JOIN latest_submission s ON s.task_id=c.id
         WHERE c.parent_id=$1 ORDER BY c.id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(db_error)?;
    let mut outputs = Outputs::new();
    let mut sources = json!({});
    let mut accepted = Vec::new();
    for row in rows {
        let task: Uuid = row.get("id");
        let state: &str = row.get("state");
        if state != "completed" && !(task == child && state == "submitted") {
            return Ok(None);
        }
        let Some(values) = row.get::<Option<Value>, _>("outputs") else {
            return Ok(None);
        };
        let version: i32 = row.get("version");
        for key in keys.iter().filter_map(Value::as_str) {
            let Some(value) = values.get(key) else {
                continue;
            };
            if outputs.contains_key(key)
                || kinds[key]
                    .as_str()
                    .is_some_and(|kind| !matches_kind(value, kind))
            {
                return Ok(None);
            }
            outputs.insert(key.to_owned(), value.clone());
            sources[key] = json!({"task":task,"submission":version});
        }
        if task != child {
            let mut summary = summarize_rework_submission("", version, row.get("sha256"), &values);
            accepted.push(json!({"task":task,"submission":version,
                "objective":row.get::<&str,_>("objective"),"delivery":row.get::<&str,_>("delivery"),
                "outputs":summary["output_refs"].take()}));
        }
    }
    if outputs.len() != keys.len() {
        return Ok(None);
    }
    let inputs = parent.get::<Option<Value>, _>("inputs").unwrap_or_default();
    let context = json!({
        "parent": {"id":id,"version":parent.get::<i32,_>("version"),
            "objective":parent.get::<&str,_>("objective"),"criteria":parent.get::<&str,_>("criteria"),
            "brief":brief,"inputs":inputs},
        "current":child,"accepted":accepted,"sources":sources
    });
    Ok(Some(Candidate { context, outputs }))
}

impl Database {
    pub(super) async fn reviewed_submission(
        &self,
        id: TaskId,
        version: i32,
        actor: EmploymentId,
    ) -> StoreResult<Option<(String, Outputs)>> {
        let decision: Option<(Uuid, Value, String)> = sqlx::query_as(
            "SELECT c.id,j.reviewed_conditions,j.progress FROM tasks c
             JOIN task_events e ON e.task_id=c.id AND e.version=c.version AND e.action='approve'
             JOIN runtime_jobs j ON j.task_id=c.id AND j.task_version=c.version-1
               AND j.employment_id=e.actor_employment AND j.purpose='review' AND j.state='done'
             WHERE c.parent_id=$1 AND c.state='completed' AND e.actor_employment=$2
               AND j.reviewed_conditions#>'{parent,version}'=to_jsonb($3::integer)
             ORDER BY e.occurred_at DESC LIMIT 1",
        )
        .bind(id.into_uuid())
        .bind(actor.into_uuid())
        .bind(version)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        let Some((child, context, progress)) = decision else {
            return Ok(None);
        };
        let reply = serde_json::from_str::<Value>(&progress).unwrap_or_default();
        if reply["action"] != "approve" || !matches_kind(&reply["reuse"], "text") {
            return Ok(None);
        }
        let Some(current) = candidate(self.pool(), child, actor).await? else {
            return Ok(None);
        };
        if current.context != context {
            return Ok(None);
        }
        Ok(Some((
            reply["reuse"].as_str().unwrap().to_owned(),
            current.outputs,
        )))
    }
}
