use super::{db_error, Database, Job, StoreResult};
use ai_company_application::knowledge::index;
use serde_json::Value;
use uuid::Uuid;

pub struct IndexBatch {
    claim: Uuid,
    keys: Vec<Uuid>,
    pub candidates: Vec<Value>,
}

impl Database {
    pub(crate) async fn attach_memory_index(&self, job: &mut Job) -> StoreResult<()> {
        if !ai_company_application::action::available(job).contains(&"open_knowledge") {
            return Ok(());
        }
        let row = sqlx::query_as::<_, (Vec<Value>, Option<Value>)>(
            "SELECT memory_index_candidates(e.agent_id,false),i.entries
             FROM employments e LEFT JOIN personal_memory_indexes i USING(agent_id)
             WHERE e.id=$1 AND e.status='active'",
        )
        .bind(job.employment.into_uuid())
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        if let Some((candidates, entries)) = row {
            let hints = index::brief(
                &candidates,
                entries
                    .as_ref()
                    .and_then(Value::as_array)
                    .map(Vec::as_slice),
            );
            if !hints.is_empty() {
                job.coordination.as_mut().unwrap()["memory_index"] = Value::Array(hints);
            }
        }
        Ok(())
    }

    /// Run only after the automatic step has committed, still under its worker
    /// and project permit. A crashed worker's claim expires after its timeout.
    pub async fn claim_memory_index(
        &self,
        job: &Job,
        seconds: f64,
    ) -> StoreResult<Option<IndexBatch>> {
        let row = sqlx::query_as::<_, (Uuid, Vec<Uuid>, Vec<Value>)>(
            "WITH batch AS MATERIALIZED (
                SELECT e.agent_id,memory_index_candidates(e.agent_id,true) AS items
                FROM runtime_jobs j JOIN employments e ON e.id=j.employment_id
                JOIN job_projects p ON p.id=j.id LEFT JOIN project_usage u USING(project_id)
                WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='done'
                  AND e.status='active' AND (p.project_id IS NULL OR u.enabled)
             ), inputs AS (
                SELECT *,ARRAY(SELECT (item->>'key')::uuid FROM unnest(items) item) AS keys
                FROM batch WHERE cardinality(items)>0
             ), claimed AS (
                INSERT INTO personal_memory_indexes AS i(agent_id,claim,claim_until)
                SELECT agent_id,gen_random_uuid(),clock_timestamp()+make_interval(secs=>$4) FROM inputs
                ON CONFLICT(agent_id) DO UPDATE SET claim=excluded.claim,claim_until=excluded.claim_until
                WHERE (i.claim IS NULL OR i.claim_until<=clock_timestamp())
                  AND i.indexed_keys<>(SELECT keys FROM inputs)
                RETURNING agent_id,claim
             )
             SELECT claim,keys,items FROM claimed JOIN inputs USING(agent_id)",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps + 1)
        .bind(seconds)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        Ok(row.map(|(claim, keys, candidates)| IndexBatch {
            claim,
            keys,
            candidates,
        }))
    }

    pub async fn finish_memory_index(
        &self,
        job: &Job,
        batch: IndexBatch,
        answer: Option<&str>,
        input: i64,
        output: i64,
    ) -> StoreResult<()> {
        let entries = answer.and_then(|text| index::consolidate(&batch.candidates, text));
        // A malformed answer or a change of employment must not replace the
        // previous index. Account for the completed call even in those cases.
        sqlx::query(
            "WITH charged AS (
                UPDATE runtime_jobs SET input_tokens=input_tokens+$3,output_tokens=output_tokens+$4
                WHERE id=$1 AND employment_id=$2 RETURNING employment_id,steps,state
             ), result AS (
                SELECT e.agent_id,CASE WHEN e.status='active' AND j.steps=$5 AND j.state='done'
                    THEN $6::jsonb END AS entries
                FROM charged j JOIN employments e ON e.id=j.employment_id
             )
             UPDATE personal_memory_indexes i SET claim=NULL,claim_until=NULL,
                 indexed_keys=CASE WHEN r.entries IS NULL THEN i.indexed_keys ELSE $7 END,
                 entries=coalesce(r.entries,i.entries)
             FROM result r WHERE i.agent_id=r.agent_id AND i.claim=$8",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(input.max(0))
        .bind(output.max(0))
        .bind(job.steps + 1)
        .bind(entries.map(Value::Array))
        .bind(batch.keys)
        .bind(batch.claim)
        .execute(self.pool())
        .await
        .map_err(db_error)?;
        Ok(())
    }
}
