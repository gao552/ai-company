//! A study notebook and its snapshots belong to the agent, not the assignment.
use super::{db_error, page, Database, Job, Result, StoreError, StoreResult, Tx};
use ai_company_application::{
    knowledge::EvidencePart,
    study::{Files, Study},
};
use serde_json::{json, Value};
use uuid::Uuid;

pub(crate) struct Observation {
    result: Value,
    snapshot: Option<Value>,
    invalid_parent: bool,
}

fn version(job: &Job) -> StoreResult<i64> {
    job.study()
        .and_then(|s| s["version"].as_i64())
        .ok_or(StoreError::StaleVersion)
}

// The reader and the sandbox have no DB access. Do not hold job locks across I/O.
// The same job step and notebook version are verified again when saving.
pub(crate) async fn observe(
    db: &Database,
    job: &Job,
    request: &Study,
    parent: Option<Uuid>,
) -> StoreResult<Observation> {
    let (valid_parent, snapshot):(bool,Option<Value>)=sqlx::query_as(
        "SELECT $5::uuid IS NULL OR EXISTS(SELECT FROM study_records WHERE study_id=st.id AND id=$5 AND kind='discover'),
         CASE WHEN $6 THEN (SELECT snapshot FROM study_records
             WHERE study_id=st.id AND snapshot IS NOT NULL ORDER BY ordinal DESC LIMIT 1) END
         FROM scoped_runtime_jobs j JOIN runtime_jobs r ON r.id=j.id
         JOIN knowledge_sessions k ON k.job_id=j.id
         JOIN employee_studies st ON st.id=k.study_id AND st.agent_id=j.agent_id
         WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND st.version=$4
           AND j.state='ready' AND r.study_steps<$7")
        .bind(job.id).bind(job.employment.into_uuid()).bind(job.steps).bind(version(job)?)
        .bind(parent).bind(matches!(request,Study::Practice{..})).bind(db.study_limit)
        .fetch_optional(db.pool()).await.map_err(db_error)?.ok_or(StoreError::StaleVersion)?;
    let mut obs = Observation {
        result: Value::Null,
        snapshot: None,
        invalid_parent: !valid_parent,
    };
    if !valid_parent {
        obs.result = json!({"error":"parent 必须是本次学习已有的子问题记录。"});
        return Ok(obs);
    }
    let call = match request {
        Study::Practice { tool, .. } => Some(tool.as_str()),
        Study::Search { .. } => Some("search"),
        Study::Fetch { .. } => Some("fetch"),
        _ => None,
    };
    let id = Uuid::new_v4();
    if let Some(name) = call {
        db.tool_started(id, name, chrono::Utc::now()).await?;
    }
    let tools = db.study_tools.as_deref();
    obs.result = match request {
        Study::Practice { tool, args, .. } => {
            if let Some(tools) = tools {
                let mut files: Files = match snapshot {
                    Some(data) => {
                        serde_json::from_value(data).map_err(|_| StoreError::StaleVersion)?
                    }
                    None => Files::new(),
                };
                let result = tools.practice(&mut files, tool, &json!(args)).await;
                if result.get("error").is_none() {
                    obs.snapshot = Some(json!(files));
                }
                result
            } else {
                json!({"error":"未启用练习环境。"})
            }
        }
        Study::Search { .. } | Study::Fetch { .. } => {
            if let Some(tools) = tools.filter(|t| t.web_enabled()) {
                let mut input = json!(request);
                input["kind"] = input["op"].take();
                input.as_object_mut().unwrap().remove("op");
                tools.read(input).await
            } else {
                json!({"error":"未获准使用公网资料。"})
            }
        }
        _ => Value::Null,
    };
    if call.is_some() {
        let exit = obs.result["exit"]
            .as_i64()
            .and_then(|x| i32::try_from(x).ok());
        let status = match obs.result["error"].as_str() {
            Some(s) if s.contains("timeout") || s.contains("超时") => "timeout",
            Some("未获准使用公网资料。") => "denied",
            Some("未启用练习环境。") => "unavailable",
            Some(_) => "failed",
            None if exit.is_some_and(|x| x != 0) => "exit_error",
            None => "ok",
        };
        db.tool_finished(id, status, exit, chrono::Utc::now())
            .await?;
    }
    Ok(obs)
}

pub(super) async fn open(
    tx: &mut Tx<'_>,
    job: &Job,
    owner: Uuid,
    question: Option<String>,
    resume: Option<Uuid>,
) -> StoreResult<()> {
    let (id, title): (Uuid, String) = if let Some(id) = resume {
        sqlx::query_as("SELECT id,question FROM employee_studies WHERE id=$1 AND agent_id=$2")
            .bind(id)
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::StaleVersion)?
    } else {
        sqlx::query_as(
            "INSERT INTO employee_studies(agent_id,question) VALUES ($1,$2) RETURNING id,question",
        )
        .bind(owner)
        .bind(question)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?
    };
    sqlx::query("INSERT INTO knowledge_sessions(job_id,question,study_id) VALUES($1,$2,$3)")
        .bind(job.id)
        .bind(title)
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

pub(super) async fn save(
    tx: &mut Tx<'_>,
    job: &Job,
    id: Uuid,
    owner: Uuid,
    result: Value,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE employee_studies SET version=version+1,result=$4,updated_at=now()
        WHERE id=$1 AND agent_id=$2 AND version=$3 RETURNING id",
    )
    .bind(id)
    .bind(owner)
    .bind(version(job)?)
    .bind(result)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    Ok(())
}

pub(super) async fn record(
    tx: &mut Tx<'_>,
    id: Uuid,
    owner: Uuid,
    request: &Study,
    parent: Option<Uuid>,
    obs: Observation,
) -> StoreResult<Value> {
    if obs.invalid_parent {
        return Ok(obs.result);
    }
    match request {
        Study::Catalog { offset } => {
            let items = sqlx::query_scalar(
                "SELECT jsonb_build_object('record',id,'kind',kind,'title',title,
                'parent',parent,'step',ordinal) FROM study_records
                WHERE study_id=$1 AND agent_id=$2 ORDER BY ordinal DESC LIMIT 13 OFFSET $3",
            )
            .bind(id)
            .bind(owner)
            .bind(i64::from(*offset))
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
            return Ok(page(items, *offset));
        }
        Study::Inspect { record } => {
            return Ok(sqlx::query_scalar(
                "SELECT jsonb_build_object('record',id,'title',title,'kind',kind,
                'parent',parent,'result',receipt->'result','content',receipt->'request'->'content')
                FROM study_records WHERE study_id=$1 AND id=$2 AND agent_id=$3",
            )
            .bind(id)
            .bind(record)
            .bind(owner)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
            .unwrap_or_else(|| json!({"error":"没有找到本次学习中的记录。"})));
        }
        _ => {}
    }
    let input = json!(request);
    let kind = &input["op"];
    let title = request.title().chars().take(160).collect::<String>();
    let record:Uuid=sqlx::query_scalar("INSERT INTO study_records(agent_id,study_id,ordinal,kind,title,parent,receipt,snapshot)
        SELECT agent_id,id,version+1,$3,$4,$5,$6,$7 FROM employee_studies WHERE agent_id=$1 AND id=$2 RETURNING id")
        .bind(owner).bind(id).bind(kind.as_str()).bind(&title).bind(parent)
        .bind(json!({"request":input,"result":obs.result})).bind(obs.snapshot)
        .fetch_one(&mut **tx).await.map_err(db_error)?;
    Ok(json!({"record":record,"kind":kind,"title":title,"parent":parent,"result":obs.result}))
}

pub(super) async fn list(tx: &mut Tx<'_>, owner: Uuid, offset: u32) -> Result<Value> {
    let items = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'question',question,'updated_at',updated_at)
        FROM employee_studies WHERE agent_id=$1 ORDER BY updated_at DESC,id LIMIT 13 OFFSET $2",
    )
    .bind(owner)
    .bind(i64::from(offset))
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(page(items, offset))
}

pub(super) async fn read(
    tx: &mut Tx<'_>,
    owner: Uuid,
    record: Uuid,
    part: &EvidencePart,
    offset: u32,
) -> Result<Option<Value>> {
    let field = match part {
        EvidencePart::Metadata => {
            return Ok(sqlx::query_scalar(
                "SELECT jsonb_build_object('record',id,'kind',kind,
            'study',study_id,'parent',parent,'title',title,'created_at',created_at)
            FROM study_records WHERE agent_id=$1 AND id=$2",
            )
            .bind(owner)
            .bind(record)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?)
        }
        EvidencePart::Receipt => "receipt",
        EvidencePart::Snapshot => "snapshot",
        EvidencePart::Text => "text",
        EvidencePart::Original => return Ok(None),
    };
    let text:Option<String>=sqlx::query_scalar("SELECT substr(body,$4,4001) FROM (
        SELECT CASE $3 WHEN 'receipt' THEN receipt::text WHEN 'snapshot' THEN snapshot::text
            WHEN 'text' THEN coalesce(receipt#>>'{result,text}',receipt#>>'{request,content}') END AS body
        FROM study_records WHERE agent_id=$1 AND id=$2) r WHERE body IS NOT NULL")
        .bind(owner).bind(record).bind(field).bind(i32::try_from(offset).unwrap_or(i32::MAX).saturating_add(1))
        .fetch_optional(&mut **tx).await.map_err(db_error)?;
    Ok(text.map(|s|{
        let mut chars=s.chars();
        let body:String=chars.by_ref().take(4000).collect();
        json!({"record":record,"text":body,"next_offset":chars.next().map(|_|u64::from(offset)+4000)})
    }))
}
