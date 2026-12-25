use crate::{repository::db_error, Database};
use ai_company_application::{
    knowledge::{Direction, Knowledge, KnowledgeStore, Reading, Relation},
    memory::{MemoryError, Result},
    ports::{StoreError, StoreResult},
    runtime::{Job, Outcome, Step},
};
use ai_company_domain::EmploymentId;
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::{Acquire, Postgres, Row, Transaction};
use uuid::Uuid;

mod association;
mod index;
mod semantic;
pub(crate) mod study;

pub(super) struct Prepared {
    pub(super) vector: Option<Vec<f32>>,
    pub(super) observation: Option<study::Observation>,
}
mod work;

type Tx<'a> = Transaction<'a, Postgres>;

#[async_trait]
impl KnowledgeStore for Database {
    async fn knowledge(&self, actor: EmploymentId, command: &Knowledge) -> Result<Value> {
        if matches!(command, Knowledge::SemanticSearch { query, .. } if query.trim().is_empty()) {
            return Err(MemoryError::Invalid);
        }
        let vector = self.semantic_query(actor, None, command).await?;
        let (mut tx, owner) = self.memory_tx(actor).await?;
        let result = self
            .apply_knowledge(&mut tx, owner, command, vector)
            .await?;
        tx.commit().await.map_err(db_error)?;
        Ok(result)
    }
}

// Advance the original job's budget and version without replacing its work or progress.
pub(super) async fn checkpoint(
    db: &Database,
    tx: &mut Tx<'_>,
    job: &Job,
    step: &Step,
    reading: Option<Reading>,
    prepared: Prepared,
    session: Option<&[u8]>,
) -> StoreResult<()> {
    let active = job.is_knowledge();
    let studying = job.study().is_some();
    let charge = studying
        && matches!(
            reading,
            Some(Reading::Study { .. } | Reading::Knowledge { .. })
        );
    let opening = matches!(reading, Some(Reading::OpenStudy { .. }));
    let (state, takeaway) = match &reading {
        Some(Reading::OpenKnowledge { .. })
            if ai_company_application::action::available(job).contains(&"open_knowledge") =>
        {
            ("ready", None)
        }
        Some(Reading::OpenStudy { .. })
            if ai_company_application::action::available(job).contains(&"open_study") =>
        {
            ("ready", None)
        }
        Some(Reading::Study { .. }) if studying => ("ready", None),
        Some(Reading::Knowledge { .. }) if active => ("ready", None),
        Some(Reading::FinishStudy { takeaway }) if studying => (
            "ready",
            takeaway.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        ),
        Some(Reading::FinishKnowledge { takeaway }) if active && !studying => (
            "ready",
            takeaway.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        ),
        None if active && step.outcome == Outcome::Failed => ("failed", None),
        _ => return Err(StoreError::StaleVersion),
    };
    let (previous, study_id, owner): (Option<Value>, Option<Uuid>, Uuid) = sqlx::query_as(
        "UPDATE runtime_jobs j SET state=$5,steps=j.steps+1,queue_position=DEFAULT,
            recovery_note=CASE WHEN $5='failed' THEN j.recovery_note END,
            input_tokens=j.input_tokens+$6,output_tokens=j.output_tokens+$7,updated_at=now(),
            team_lookup=CASE WHEN (j.team_lookup->>'step')::bigint=j.steps
                THEN jsonb_set(j.team_lookup,'{step}',to_jsonb(j.steps+1)) END,
            tool_session=coalesce($8,j.tool_session),knowledge_takeaway=$9,study_steps=j.study_steps+$11
         FROM scoped_runtime_jobs s LEFT JOIN knowledge_sessions k ON k.job_id=s.id
         LEFT JOIN employee_studies st ON st.id=k.study_id AND st.agent_id=s.agent_id
         WHERE s.id=j.id AND j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.purpose=$4
            AND j.state='ready' AND (k.job_id IS NOT NULL)=$10 AND (k.study_id IS NOT NULL)=$12
            AND (NOT $13 OR j.study_steps<$14)
            RETURNING coalesce(st.result,k.result),k.study_id,s.agent_id",
    )
    .bind(job.id)
    .bind(job.employment.into_uuid())
    .bind(job.steps)
    .bind(&job.purpose)
    .bind(state)
    .bind(step.input_tokens)
    .bind(step.output_tokens)
    .bind(session.filter(|_| !active))
    .bind(takeaway)
    .bind(active)
    .bind(i32::from(charge))
    .bind(studying)
    .bind(charge || opening)
    .bind(db.study_limit)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    let (command, memo) = match reading {
        Some(Reading::OpenKnowledge { question }) => {
            sqlx::query("INSERT INTO knowledge_sessions(job_id,question) VALUES ($1,$2)")
                .bind(job.id)
                .bind(question)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            return Ok(());
        }
        Some(Reading::OpenStudy { question, resume }) => {
            return study::open(tx, job, owner, question, resume).await;
        }
        Some(Reading::Study {
            request,
            parent,
            memo,
        }) => {
            let id = study_id.ok_or(StoreError::StaleVersion)?;
            let mut result = study::record(
                tx,
                id,
                owner,
                &request,
                parent,
                prepared.observation.ok_or(StoreError::StaleVersion)?,
            )
            .await?;
            request.keep_context(
                &previous.ok_or(StoreError::StaleVersion)?,
                memo,
                &mut result,
            );
            return study::save(tx, job, id, owner, result).await;
        }
        Some(Reading::FinishKnowledge { .. } | Reading::FinishStudy { .. }) => {
            sqlx::query("DELETE FROM knowledge_sessions WHERE job_id=$1")
                .bind(job.id)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
            return Ok(());
        }
        Some(Reading::Knowledge { request, memo }) => (request, memo),
        None => return Ok(()),
    };
    sqlx::query("SELECT agent_id FROM employments WHERE id=$1 AND status='active' FOR SHARE")
        .bind(job.employment.into_uuid())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
    let mut save = tx.begin().await.map_err(db_error)?;
    let mut result = match db
        .apply_knowledge(&mut save, owner, &command, prepared.vector)
        .await
    {
        Ok(value) => {
            save.commit().await.map_err(db_error)?;
            value
        }
        Err(MemoryError::Store(error)) => return Err(error),
        Err(_) => {
            save.rollback().await.map_err(db_error)?;
            json!({"error":"操作未生效，请核对本人条目、版本或依据记录。可继续查阅。"})
        }
    };
    command.keep_context(
        &previous.ok_or(StoreError::StaleVersion)?,
        memo,
        &mut result,
    );
    if let Some(id) = study_id {
        return study::save(tx, job, id, owner, result).await;
    }
    sqlx::query("UPDATE knowledge_sessions SET result=$2 WHERE job_id=$1")
        .bind(job.id)
        .bind(result)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    Ok(())
}

fn page(mut items: Vec<Value>, offset: u32) -> Value {
    let more = items.len() > 12;
    items.truncate(12);
    json!({"items":items,"next_offset":more.then_some(u64::from(offset)+12)})
}

async fn evidence_page(
    tx: &mut Tx<'_>,
    owner: Uuid,
    request: Option<Uuid>,
    query: &str,
    offset: u32,
) -> Result<Value> {
    let items = sqlx::query_scalar("SELECT jsonb_strip_nulls(jsonb_build_object('record',id,'request',request_id,'study',study_id,'kind',kind,'ordinal',ordinal,'title',title))
        FROM (SELECT id,request_id,NULL::uuid AS study_id,kind,ordinal,title FROM training_records
              WHERE agent_id=$1 AND ($2::uuid IS NULL OR request_id=$2)
              UNION ALL SELECT id,NULL,study_id,kind,ordinal,title FROM study_evidence
              WHERE agent_id=$1 AND $2 IS NULL) r
        WHERE strpos(lower(title),lower($3))>0 ORDER BY request_id,study_id,kind,ordinal LIMIT 13 OFFSET $4")
        .bind(owner).bind(request).bind(query).bind(i64::from(offset)).fetch_all(&mut **tx).await.map_err(db_error)?;
    Ok(page(items, offset))
}

async fn evidence_for_revision(
    tx: &mut Tx<'_>,
    owner: Uuid,
    revision: Uuid,
    previous: Option<Uuid>,
    evidence: &[Uuid],
) -> Result<()> {
    if let Some(parent) = previous {
        sqlx::query(
            "INSERT INTO knowledge_evidence(agent_id,revision,training_id,event_id,inspection_id,verification_id,study_record)
            SELECT agent_id,$2,training_id,event_id,inspection_id,verification_id,study_record FROM knowledge_evidence
            WHERE agent_id=$1 AND revision=$3",
        )
        .bind(owner)
        .bind(revision)
        .bind(parent)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
    }
    if !evidence.is_empty() {
        let inserted = sqlx::query(
            "INSERT INTO knowledge_evidence(agent_id,revision,training_id,event_id,inspection_id,verification_id,study_record)
            SELECT agent_id,$2::uuid,id,NULL::uuid,NULL::uuid,NULL::uuid,NULL::uuid FROM training_records WHERE agent_id=$1 AND id=ANY($3)
            UNION ALL
            SELECT agent_id,$2,NULL,NULL,NULL,NULL,id FROM study_evidence WHERE agent_id=$1 AND id=ANY($3)
            UNION ALL
            SELECT $1,$2,NULL,
                   CASE WHEN kind NOT IN ('inspection','verification') THEN id END,
                   CASE WHEN kind='inspection' THEN id END,
                   CASE WHEN kind='verification' THEN id END,NULL
            FROM personal_work($1) WHERE id=ANY($3)
            ON CONFLICT DO NOTHING",
        )
        .bind(owner)
        .bind(revision)
        .bind(evidence)
        .execute(&mut **tx)
        .await
        .map_err(db_error)?;
        if inserted.rows_affected() != evidence.len() as u64 {
            return Err(MemoryError::Invalid);
        }
    }
    Ok(())
}

async fn links(
    tx: &mut Tx<'_>,
    owner: Uuid,
    id: Uuid,
    relation: Option<&Relation>,
    direction: &Direction,
    offset: u32,
) -> Result<Value> {
    let items = sqlx::query_scalar(
        "SELECT jsonb_build_object('source',l.source,'target',l.target,
            'relation',l.relation,'description',l.description,'id',e.entry_key,'kind',e.layer,
            'title',e.title,'version',e.version,'excerpt',left(e.content,160))
         FROM knowledge_links l JOIN memory_entries e ON e.agent_id=l.agent_id
            AND e.entry_key=(CASE WHEN l.source=$2 THEN l.target ELSE l.source END)::text
            AND e.status='active' AND e.title IS NOT NULL
         WHERE l.agent_id=$1 AND (($3 AND l.source=$2) OR ($4 AND l.target=$2))
           AND ($5::text IS NULL OR l.relation=$5)
         ORDER BY l.source,l.target,l.relation LIMIT 13 OFFSET $6",
    )
    .bind(owner)
    .bind(id)
    .bind(!matches!(direction, Direction::Incoming))
    .bind(!matches!(direction, Direction::Outgoing))
    .bind(relation.map(Relation::name))
    .bind(i64::from(offset))
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(page(items, offset))
}

impl Database {
    async fn apply_knowledge(
        &self,
        tx: &mut Tx<'_>,
        owner: Uuid,
        command: &Knowledge,
        vector: Option<Vec<f32>>,
    ) -> Result<Value> {
        use Knowledge::*;
        if !command.valid() {
            return Err(MemoryError::Invalid);
        }
        match command {
            CreateTopic { title, content } | SaveKnowledge { title, content, .. } => {
                let (kind, records): (&str, &[Uuid]) =
                    if let SaveKnowledge { evidence, .. } = command {
                        ("knowledge", evidence)
                    } else {
                        ("topic", &[])
                    };
                let id = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO memory_entries(agent_id,id,layer,entry_key,version,title,content)
                    VALUES($1,$2,$3,$2::uuid::text,1,$4,$5)",
                )
                .bind(owner)
                .bind(id)
                .bind(kind)
                .bind(title)
                .bind(if content.trim().is_empty() {
                    title
                } else {
                    content
                })
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
                evidence_for_revision(tx, owner, id, None, records).await?;
                Ok(json!({"id":id,"version":1}))
            }
            ReviseKnowledge { id, expected, .. } | AttachEvidence { id, expected, .. } => {
                let old = sqlx::query("UPDATE memory_entries SET status='superseded'
                    WHERE agent_id=$1 AND entry_key=$2 AND version=$3 AND title IS NOT NULL AND status='active'
                    RETURNING id,layer,title,content")
                    .bind(owner).bind(id.to_string()).bind(expected)
                    .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(MemoryError::Conflict)?;
                // An explicit evidence list replaces the set. Otherwise keep the previous references.
                let mut previous = Some(old.get("id"));
                let (title, content, records): (&str, &str, &[Uuid]) = match command {
                    ReviseKnowledge {
                        title,
                        content,
                        evidence,
                        ..
                    } => {
                        if evidence.is_some() {
                            previous = None;
                        }
                        (title, content, evidence.as_deref().unwrap_or_default())
                    }
                    AttachEvidence { record, .. } => (
                        old.get("title"),
                        old.get("content"),
                        std::slice::from_ref(record),
                    ),
                    _ => unreachable!(),
                };
                let version = expected + 1;
                let revision = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO memory_entries(agent_id,id,layer,entry_key,version,title,content)
                    VALUES($1,$2,$3,$4,$5,$6,$7)",
                )
                .bind(owner)
                .bind(revision)
                .bind(old.get::<&str, _>("layer"))
                .bind(id.to_string())
                .bind(version)
                .bind(title)
                .bind(content)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?;
                evidence_for_revision(tx, owner, revision, previous, records).await?;
                Ok(json!({"id":id,"version":version}))
            }
            ArchiveKnowledge { id, expected } => {
                sqlx::query(
                    "UPDATE memory_entries SET status='archived' WHERE agent_id=$1 AND entry_key=$2
                    AND title IS NOT NULL AND version=$3 AND status='active' RETURNING id",
                )
                .bind(owner)
                .bind(id.to_string())
                .bind(expected)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_error)?
                .ok_or(MemoryError::Conflict)?;
                Ok(json!({"archived":id}))
            }
            LinkKnowledge {
                source,
                target,
                relation,
                description,
            } => {
                let nodes = sqlx::query(
                    "SELECT id FROM memory_entries WHERE agent_id=$1 AND entry_key IN ($2,$3)
                    AND title IS NOT NULL AND status='active' FOR SHARE",
                )
                .bind(owner)
                .bind(source.to_string())
                .bind(target.to_string())
                .fetch_all(&mut **tx)
                .await
                .map_err(db_error)?;
                if nodes.len() != 2 {
                    return Err(MemoryError::Invalid);
                }
                sqlx::query("INSERT INTO knowledge_links VALUES($1,$2,$3,$4,$5)
                    ON CONFLICT (agent_id,source,target,relation) DO UPDATE SET description=excluded.description")
                    .bind(owner).bind(source).bind(target).bind(relation.name()).bind(description)
                    .execute(&mut **tx).await.map_err(db_error)?;
                Ok(json!({"linked":true}))
            }
            UnlinkKnowledge {
                source,
                target,
                relation,
            } => {
                let change = sqlx::query("DELETE FROM knowledge_links WHERE agent_id=$1 AND source=$2 AND target=$3 AND relation=$4")
                    .bind(owner).bind(source).bind(target).bind(relation.name()).execute(&mut **tx).await.map_err(db_error)?;
                Ok(json!({"unlinked":change.rows_affected()==1}))
            }
            SemanticSearch { offset, .. } => {
                self.semantic_results(tx, owner, vector, *offset).await
            }
            Search { query, offset } => {
                let items = sqlx::query_scalar(
                    "SELECT jsonb_build_object('id',entry_key,'title',title,'kind',layer,
                    'version',version,'excerpt',left(content,160)) FROM memory_entries
                    WHERE agent_id=$1 AND title IS NOT NULL AND status='active'
                    AND string_to_array(lower(title||' '||content),NULL) @> string_to_array(lower($2),NULL)
                    AND strpos(lower(title||' '||content),lower($2))>0
                    ORDER BY created_at DESC,id LIMIT 13 OFFSET $3",
                )
                .bind(owner)
                .bind(query.trim())
                .bind(i64::from(*offset))
                .fetch_all(&mut **tx)
                .await
                .map_err(db_error)?;
                let mut result = page(items, *offset);
                result["query"] = json!(query);
                result["evidence"] = evidence_page(tx, owner, None, query.trim(), *offset).await?;
                result["work"] = work::history(tx, owner, None, query.trim(), *offset).await?;
                Ok(result)
            }
            ExpandTopic {
                id,
                recursive,
                query,
                offset,
            } => {
                // UNION deduplicates stable IDs across cycles and shared subtopics.
                // Filter after traversal so a non-matching parent never hides a hit.
                let items = sqlx::query_scalar(
                    "WITH RECURSIVE branch(id) AS (
                        SELECT $2::uuid FROM memory_entries WHERE agent_id=$1 AND entry_key=$2::text
                            AND layer='topic' AND status='active'
                        UNION
                        SELECT l.target FROM branch b JOIN knowledge_links l
                            ON l.agent_id=$1 AND l.source=b.id AND l.relation='contains'
                        JOIN memory_entries e ON e.agent_id=l.agent_id AND e.entry_key=l.target::text
                            AND e.title IS NOT NULL AND e.status='active'
                        WHERE $3 OR b.id=$2
                    )
                    SELECT jsonb_build_object('id',b.id,'kind',e.layer,'title',e.title,
                        'version',e.version,'excerpt',left(e.content,160))
                    FROM branch b JOIN memory_entries e ON e.agent_id=$1 AND e.entry_key=b.id::text
                        AND e.title IS NOT NULL AND e.status='active'
                    WHERE b.id<>$2 AND strpos(lower(e.title||' '||e.content),lower($4))>0
                    ORDER BY e.layer='topic' DESC,e.title,b.id LIMIT 13 OFFSET $5",
                )
                .bind(owner).bind(id).bind(recursive).bind(query.trim()).bind(i64::from(*offset))
                .fetch_all(&mut **tx).await.map_err(db_error)?;
                Ok(page(items, *offset))
            }
            ListLinks {
                id,
                relation,
                direction,
                offset,
            } => links(tx, owner, *id, relation.as_ref(), direction, *offset).await,
            KnowledgeHistory { id, query, offset } => {
                let items = sqlx::query_scalar(
                    "SELECT jsonb_build_object('id',entry_key,'kind',layer,'title',title,
                        'version',version,'status',status,'created_at',created_at,'excerpt',left(content,160))
                     FROM memory_entries WHERE agent_id=$1 AND title IS NOT NULL
                       AND ($2::uuid IS NULL OR entry_key=$2::text)
                       AND strpos(lower(title||' '||content),lower($3))>0
                     ORDER BY created_at DESC,version DESC,id LIMIT 13 OFFSET $4",
                )
                .bind(owner).bind(id).bind(query.trim()).bind(i64::from(*offset))
                .fetch_all(&mut **tx).await.map_err(db_error)?;
                Ok(page(items, *offset))
            }
            WorkHistory {
                task_id,
                query,
                offset,
            } => work::history(tx, owner, *task_id, query.trim(), *offset).await,
            ReadKnowledge {
                id,
                version,
                offset,
            } => {
                let mut node: Value = sqlx::query_scalar("WITH selected AS (
                    SELECT * FROM memory_entries WHERE agent_id=$1 AND entry_key=$2 AND title IS NOT NULL
                      AND (($3::int IS NULL AND status='active') OR version=$3)
                ), used AS (
                    INSERT INTO knowledge_usage(agent_id,revision) SELECT agent_id,id FROM selected WHERE $4
                    ON CONFLICT (agent_id,revision) DO UPDATE
                    SET usage_count=knowledge_usage.usage_count+1,last_usage=clock_timestamp()
                )
                SELECT jsonb_build_object('id',entry_key,'kind',layer,
                    'title',title,'content',content,'version',version,'status',status,'created_at',created_at,
                    'evidence',ARRAY(SELECT CASE WHEN k.training_id IS NOT NULL THEN
                        jsonb_build_object('record',r.id,'title',r.title,'kind',r.kind,'request',r.request_id)
                      WHEN k.study_record IS NOT NULL THEN jsonb_build_object('record',sr.id,'title',sr.title,'kind',sr.kind,'study',sr.study_id)
                      ELSE jsonb_strip_nulls(jsonb_build_object('record',w.id,'title',left(w.title,160),
                        'kind',w.kind,'task_id',w.task_id,'task_version',w.task_version,
                        'submission_version',w.submission_version,'preview_version',w.preview_version)) END
                      FROM knowledge_evidence k
                      LEFT JOIN training_records r ON r.agent_id=k.agent_id AND r.id=k.training_id
                      LEFT JOIN study_records sr ON sr.agent_id=k.agent_id AND sr.id=k.study_record
                      LEFT JOIN personal_work($1) w ON k.study_record IS NULL AND k.training_id IS NULL AND w.id=k.record_id
                      WHERE k.agent_id=e.agent_id AND k.revision=e.id ORDER BY r.kind,r.ordinal,k.record_id))
                    FROM selected e")
                    .bind(owner).bind(id.to_string()).bind(version).bind(*offset == 0)
                    .fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(MemoryError::Invalid)?;
                node["links"] = links(tx, owner, *id, None, &Direction::Both, *offset).await?;
                Ok(node)
            }
            ListStudies { offset } => study::list(tx, owner, *offset).await,
            ListEvidence { request, offset } => {
                evidence_page(tx, owner, *request, "", *offset).await
            }
            ReadEvidence {
                record,
                part,
                offset,
            } => {
                if let Some(result) = study::read(tx, owner, *record, part, *offset).await? {
                    return Ok(result);
                }
                if let Some(result) = work::read(tx, owner, *record, part, *offset).await? {
                    return Ok(result);
                }
                crate::training::read(
                    tx,
                    self.training_root.as_deref(),
                    owner,
                    *record,
                    part,
                    *offset,
                )
                .await
            }
        }
    }
}
