use crate::{repository::db_error, Database};
use ai_company_application::{
    knowledge::{Knowledge, KnowledgeStore},
    memory::{MemoryError, Result},
    ports::{StoreError, StoreResult},
};
use ai_company_domain::EmploymentId;
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::{Acquire, Postgres, Row, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;

#[async_trait]
impl KnowledgeStore for Database {
    async fn knowledge(&self, actor: EmploymentId, command: &Knowledge) -> Result<Value> {
        let (mut tx, owner) = self.memory_tx(actor).await?;
        let result = self.apply_knowledge(&mut tx, owner, command).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(result)
    }
}

pub(super) async fn coordinate(
    db: &Database,
    tx: &mut Tx<'_>,
    job: &ai_company_application::runtime::Job,
    command: &Knowledge,
    memo: Option<String>,
) -> StoreResult<()> {
    let owner: Uuid = sqlx::query_scalar(
        "SELECT agent_id FROM employments WHERE id=$1 AND status='active' FOR SHARE",
    )
    .bind(job.employment.into_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(StoreError::StaleVersion)?;
    let mut save = tx.begin().await.map_err(db_error)?;
    let mut result = match db.apply_knowledge(&mut save, owner, command).await {
        Ok(value) => {
            save.commit().await.map_err(db_error)?;
            value
        }
        Err(MemoryError::Store(error)) => return Err(error),
        Err(_) => {
            save.rollback().await.map_err(db_error)?;
            json!({"error":"操作未生效，请核对本人条目、版本或培训档案。可继续工作。"})
        }
    };
    let previous = job
        .coordination
        .as_ref()
        .map(|c| &c["knowledge"])
        .unwrap_or(&Value::Null);
    command.keep_context(previous, memo, &mut result);
    sqlx::query("UPDATE runtime_jobs SET knowledge_result=$2 WHERE id=$1")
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
    let items = sqlx::query_scalar("SELECT jsonb_build_object('record',id,'request',request_id,'kind',kind,'ordinal',ordinal,'title',title)
        FROM training_records WHERE agent_id=$1 AND ($2::uuid IS NULL OR request_id=$2)
        AND strpos(lower(title),lower($3))>0 ORDER BY request_id,kind,ordinal LIMIT 13 OFFSET $4")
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
            "INSERT INTO knowledge_evidence SELECT agent_id,$2,record_id FROM knowledge_evidence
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
            "INSERT INTO knowledge_evidence
            SELECT agent_id,$2,id FROM training_records WHERE agent_id=$1 AND id=ANY($3)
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

impl Database {
    async fn apply_knowledge(
        &self,
        tx: &mut Tx<'_>,
        owner: Uuid,
        command: &Knowledge,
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
                Ok(result)
            }
            ReadKnowledge {
                id,
                version,
                offset,
            } => {
                let mut node: Value = sqlx::query_scalar("SELECT jsonb_build_object('id',entry_key,'kind',layer,
                    'title',title,'content',content,'version',version,'status',status,'created_at',created_at,
                    'evidence',ARRAY(SELECT jsonb_build_object('record',r.id,'title',r.title,'kind',r.kind,'request',r.request_id)
                      FROM knowledge_evidence k JOIN training_records r ON r.agent_id=k.agent_id AND r.id=k.record_id
                      WHERE k.agent_id=e.agent_id AND k.revision=e.id ORDER BY r.kind,r.ordinal,r.id))
                    FROM memory_entries e WHERE agent_id=$1 AND entry_key=$2 AND title IS NOT NULL AND
                    (($3::int IS NULL AND status='active') OR version=$3)")
                    .bind(owner).bind(id.to_string()).bind(version).fetch_optional(&mut **tx).await.map_err(db_error)?.ok_or(MemoryError::Invalid)?;
                let links = sqlx::query_scalar("SELECT jsonb_build_object('source',l.source,'target',l.target,
                    'relation',l.relation,'description',l.description,'title',e.title,'version',e.version)
                    FROM knowledge_links l JOIN memory_entries e ON e.agent_id=l.agent_id
                    AND e.entry_key=(CASE WHEN l.source=$2 THEN l.target ELSE l.source END)::text
                    AND e.status='active' AND e.title IS NOT NULL
                    WHERE l.agent_id=$1 AND (l.source=$2 OR l.target=$2)
                    ORDER BY l.source,l.target,l.relation LIMIT 13 OFFSET $3")
                    .bind(owner).bind(id).bind(i64::from(*offset)).fetch_all(&mut **tx).await.map_err(db_error)?;
                node["links"] = page(links, *offset);
                Ok(node)
            }
            ListEvidence { request, offset } => {
                evidence_page(tx, owner, *request, "", *offset).await
            }
            ReadEvidence {
                record,
                part,
                offset,
            } => {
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
