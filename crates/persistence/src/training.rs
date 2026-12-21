//! Keep the company's learning archives outside project workspaces. Database
//! ownership comes from the completed appointment, never a candidate name.
use crate::{repository::db_error, Database};
use ai_company_application::{
    knowledge::EvidencePart,
    memory::{MemoryError, Result},
    training_archive,
};
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use std::path::Path;
use uuid::Uuid;

impl Database {
    /// Called after the hiring transaction commits and at server startup.
    /// Unfinished imports stay eligible, including after a process interruption.
    pub async fn import_training(&self, request: Option<Uuid>) {
        let Some(root) = &self.training_root else {
            return;
        };
        let pending = sqlx::query_as::<_,(Uuid,Uuid,Value)>(
            "SELECT r.request_id,e.agent_id,r.handbook FROM role_training r
             JOIN hiring_requests h ON h.id=r.request_id JOIN employments e ON e.id=r.employment_id
             WHERE h.status='fulfilled' AND r.completed_at IS NOT NULL AND r.knowledge_imported_at IS NULL
               AND ($1::uuid IS NULL OR r.request_id=$1)")
            .bind(request).fetch_all(self.pool()).await;
        let rows = match pending {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error,"cannot list pending training archives");
                return;
            }
        };
        for (id, owner, book) in rows {
            let path = root.join(id.to_string()).join("graph.json");
            let archive = tokio::task::spawn_blocking(move || {
                let bytes = std::fs::read(path).ok()?;
                training_archive::prepare(id, &bytes, &book)
            })
            .await;
            let Ok(Some(archive)) = archive else {
                tracing::warn!(%id,"training archive missing or invalid, will retry on startup");
                continue;
            };
            if let Err(error) = self.import_archive(id, owner, archive).await {
                tracing::warn!(%id,%error,"training import rolled back, will retry on startup");
            }
        }
    }

    async fn import_archive(
        &self,
        request: Uuid,
        owner: Uuid,
        archive: training_archive::Archive,
    ) -> std::result::Result<(), sqlx::Error> {
        let mut tx = self.pool().begin().await?;
        // Claim and populate in the same transaction, including for concurrent starts.
        let claimed = sqlx::query("UPDATE role_training r SET knowledge_imported_at=now()
            FROM employments e JOIN hiring_requests h ON h.id=$1 AND h.status='fulfilled'
            WHERE r.request_id=$1 AND r.employment_id=e.id AND e.agent_id=$2 AND r.knowledge_imported_at IS NULL")
            .bind(request).bind(owner).execute(&mut *tx).await?;
        if claimed.rows_affected() == 0 {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO training_records(agent_id,id,request_id,kind,ordinal,title,metadata)
            SELECT $1,id,$2,kind,ordinal,title,metadata FROM jsonb_to_recordset($3)
            AS r(id uuid,kind text,ordinal int,title text,metadata jsonb)",
        )
        .bind(owner)
        .bind(request)
        .bind(Value::Array(archive.records))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO memory_entries(agent_id,id,layer,entry_key,title,content,version)
            SELECT $1,id,kind,id::text,title,content,1 FROM jsonb_to_recordset($2)
            AS n(id uuid,kind text,title text,content text)",
        )
        .bind(owner)
        .bind(Value::Array(archive.nodes))
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO knowledge_links(agent_id,source,target,relation,description)
            SELECT $1,source,target,'contains',description FROM jsonb_to_recordset($2)
            AS l(source uuid,target uuid,description text)",
        )
        .bind(owner)
        .bind(Value::Array(archive.links))
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO knowledge_evidence(agent_id,revision,training_id)
            SELECT DISTINCT $1,revision,record FROM jsonb_to_recordset($2) AS k(revision uuid,record uuid)")
            .bind(owner).bind(Value::Array(archive.evidence)).execute(&mut *tx).await?;
        tx.commit().await
    }
}

fn chunk(text: &str, offset: u32) -> Value {
    let mut chars = text.chars().skip(offset as usize);
    let body: String = chars.by_ref().take(4000).collect();
    let next = chars.next().map(|_| u64::from(offset) + 4000);
    json!({"text":body,"next_offset":next})
}

pub(super) async fn read(
    tx: &mut Transaction<'_, Postgres>,
    root: Option<&Path>,
    owner: Uuid,
    record: Uuid,
    part: &EvidencePart,
    offset: u32,
) -> Result<Value> {
    use EvidencePart::*;
    let (request, kind, metadata): (Uuid, String, Value) = sqlx::query_as(
        "SELECT request_id,kind,metadata FROM training_records WHERE agent_id=$1 AND id=$2",
    )
    .bind(owner)
    .bind(record)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(MemoryError::Invalid)?;
    let (folder, key, extension) = match (kind.as_str(), part) {
        (_, Metadata) => return Ok(json!({"request":request,"kind":kind,"metadata":metadata})),
        ("material", Text) => ("materials", "sha256", "json"),
        ("material", Original) => ("materials", "sha256", "bin"),
        ("practice", Receipt) => ("practice", "receipt", "json"),
        ("practice", Snapshot) => ("practice", "snapshot", "json"),
        _ => return Err(MemoryError::Invalid),
    };
    // Resolve only content-addressed names from the archive, never arbitrary paths.
    let name = metadata[key].as_str().ok_or(MemoryError::Invalid)?;
    let hash = if folder == "practice" {
        name.strip_suffix(".json").ok_or(MemoryError::Invalid)?
    } else {
        name
    };
    if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(MemoryError::Invalid);
    }
    let path = root
        .ok_or(MemoryError::Invalid)?
        .join(request.to_string())
        .join(folder)
        .join(format!("{hash}.{extension}"));
    let material = matches!(part, Text);
    let data = tokio::task::spawn_blocking(move || -> Option<Value> {
        if extension == "bin" {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = std::fs::File::open(path).ok()?;
            let len = file.metadata().ok()?.len();
            file.seek(SeekFrom::Start(offset.into())).ok()?;
            let mut bytes = Vec::new();
            file.take(2048).read_to_end(&mut bytes).ok()?;
            let end = u64::from(offset) + bytes.len() as u64;
            return Some(json!({"hex":hex::encode(bytes),"next_offset":(end<len).then_some(end)}));
        }
        let text = std::fs::read_to_string(path).ok()?;
        if material {
            let doc: Value = serde_json::from_str(&text).ok()?;
            Some(chunk(doc["text"].as_str()?, offset))
        } else {
            Some(chunk(&text, offset))
        }
    })
    .await
    .map_err(|_| MemoryError::Invalid)?;
    Ok(data.unwrap_or_else(|| json!({"error":"原始培训文件缺失或不能读取","record":record})))
}
