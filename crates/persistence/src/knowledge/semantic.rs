//! The cache holds only normalized vectors. Never use it as an access list.
use super::{db_error, page, Database, Job, Knowledge, Result, StoreResult, Tx};
use ai_company_domain::EmploymentId;
use serde_json::{json, Value};
use sqlx::QueryBuilder;
use uuid::Uuid;

fn normalize(mut vector: Vec<f32>) -> Option<Vec<f32>> {
    let norm = vector
        .iter()
        .map(|&v| f64::from(v).powi(2))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm == 0.0 {
        return None;
    }
    for v in &mut vector {
        *v = (f64::from(*v) / norm) as f32;
    }
    Some(vector)
}

impl Database {
    /// Refresh only this employee's missing chunks, without holding a transaction
    /// open during inference. The caller rechecks the employment and step afterwards.
    pub(crate) async fn semantic_query(
        &self,
        actor: EmploymentId,
        job: Option<&Job>,
        command: &Knowledge,
    ) -> StoreResult<Option<Vec<f32>>> {
        let (Knowledge::SemanticSearch { query, .. }, Some(model)) = (command, &self.embeddings)
        else {
            return Ok(None);
        };
        if !command.valid() {
            return Ok(None);
        }
        let (owner, text): (Uuid, String) = if let Some(job) = job {
            // Only a current reading session can use an implicit task. Never
            // accept a task ID, assignment payload or employment from the model.
            sqlx::query_as(
                "SELECT j.agent_id,coalesce(nullif($4,''),
                     CASE WHEN t.id IS NOT NULL THEN concat_ws(E'\n',left(t.objective,240),left(t.criteria,143)) END,
                     left(p.title,384))
                 FROM scoped_runtime_jobs j JOIN knowledge_sessions k ON k.job_id=j.id
                 LEFT JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
                 LEFT JOIN employee_plans p ON p.job_id=j.id AND p.closed_at IS NULL
                 WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready'",
            )
            .bind(job.id).bind(actor.into_uuid()).bind(job.steps).bind(query.trim())
            .fetch_optional(self.pool()).await.map_err(db_error)?
            .ok_or(super::StoreError::StaleVersion)?
        } else {
            let Some(owner) = sqlx::query_scalar(
                "SELECT agent_id FROM employments WHERE id=$1 AND status='active'",
            )
            .bind(actor.into_uuid())
            .fetch_optional(self.pool())
            .await
            .map_err(db_error)?
            else {
                return Ok(None);
            };
            (owner, query.trim().to_owned())
        };
        let Some(mut response) = model.embed(&[text]).await else {
            return Ok(None);
        };
        let Some(vector) = response.pop().and_then(normalize) else {
            return Ok(None);
        };
        let missing: Vec<(Vec<u8>, String)> = sqlx::query_as(
            "WITH docs AS MATERIALIZED (
                SELECT DISTINCT ON (fingerprint) fingerprint,body FROM personal_semantic_chunks($1)
             ), obsolete AS (
                DELETE FROM semantic_vectors v WHERE v.agent_id=$1
                  AND NOT EXISTS (SELECT FROM docs d WHERE d.fingerprint=v.fingerprint)
             )
             SELECT d.fingerprint,d.body FROM docs d WHERE NOT EXISTS (
                SELECT FROM semantic_vectors v WHERE v.agent_id=$1 AND v.fingerprint=d.fingerprint
                  AND v.model=$2 AND cardinality(v.embedding)=$3)
             ORDER BY d.fingerprint",
        )
        .bind(owner)
        .bind(model.model())
        .bind(vector.len() as i32)
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        for batch in missing.chunks(16) {
            let inputs: Vec<_> = batch.iter().map(|(_, text)| text.clone()).collect();
            let Some(rows) = model.embed(&inputs).await else {
                return Ok(None);
            };
            if rows.len() != batch.len() || rows.iter().any(|v| v.len() != vector.len()) {
                return Ok(None);
            }
            let Some(vectors) = rows.into_iter().map(normalize).collect::<Option<Vec<_>>>() else {
                return Ok(None);
            };
            let mut insert = QueryBuilder::new(
                "INSERT INTO semantic_vectors(agent_id,fingerprint,model,embedding) ",
            );
            insert.push_values(batch.iter().zip(vectors), |mut row, ((hash, _), v)| {
                row.push_bind(owner)
                    .push_bind(hash)
                    .push_bind(model.model())
                    .push_bind(v);
            });
            insert.push(
                " ON CONFLICT (agent_id,fingerprint) DO UPDATE SET
                model=excluded.model,embedding=excluded.embedding",
            );
            insert
                .build()
                .execute(self.pool())
                .await
                .map_err(db_error)?;
        }
        Ok(Some(vector))
    }

    pub(super) async fn semantic_results(
        &self,
        tx: &mut Tx<'_>,
        owner: Uuid,
        query: Option<Vec<f32>>,
        offset: u32,
    ) -> Result<Value> {
        let (Some(query), Some(model)) = (query, &self.embeddings) else {
            return Ok(json!({"available":false,"items":[],
                "error":"语义检索暂不可用，可使用 search、expand_topic 或 work_history。"}));
        };
        // Cosine similarity for unit vectors. A long source occupies one result,
        // with the excerpt of its best matching chunk.
        let items = sqlx::query_scalar(
            "WITH ranked AS (
                SELECT DISTINCT ON (s.source,s.source_id) s.source,s.source_id,s.item,s.body,
                    (SELECT sum(x::float8*y) FROM unnest(v.embedding,$3::real[]) e(x,y)) AS score
                FROM personal_semantic_chunks($1) s JOIN semantic_vectors v
                  ON v.agent_id=$1 AND v.fingerprint=s.fingerprint AND v.model=$2
                    AND cardinality(v.embedding)=cardinality($3::real[])
                ORDER BY s.source,s.source_id,score DESC,s.part
             )
             SELECT item || jsonb_build_object('source',source,'score',round(score::numeric,5),
                'excerpt',left(body,160))
             FROM ranked WHERE score>0 ORDER BY score DESC,source,source_id LIMIT 13 OFFSET $4",
        )
        .bind(owner)
        .bind(model.model())
        .bind(query)
        .bind(i64::from(offset))
        .fetch_all(&mut **tx)
        .await
        .map_err(db_error)?;
        let mut result = page(items, offset);
        result["available"] = json!(true);
        Ok(result)
    }
}
