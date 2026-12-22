use super::{db_error, Database, Job, Knowledge, KnowledgeStore, Result, StoreResult};
use ai_company_application::runtime::RuntimeStore;
use serde_json::Value;
use sqlx::Row;

impl Database {
    /// Only the automatic dispatcher claims events. Polling a job and reading
    /// knowledge never start inference. No locks are held during model calls.
    pub async fn association_candidates(&self, job: &Job) -> Result<Option<(String, Vec<Value>)>> {
        let Some(context) = &job.coordination else {
            return Ok(None);
        };
        // Changing the task revision or phase creates a new job. Within the
        // same job only new inspection feedback warrants another lookup.
        if self.embeddings.is_none()
            || job.is_knowledge()
            || (job.steps > 0 && context["inspection"]["feedback"][0].is_null())
            || !matches!(
                job.purpose.as_str(),
                "plan" | "execute" | "review" | "unblock" | "integrate"
            )
        {
            return Ok(None);
        }
        let row = sqlx::query(
            "UPDATE runtime_jobs j SET association_event=coalesce(i.id,e.record_id)
             FROM scoped_runtime_jobs s
             JOIN tasks t ON t.id=s.task_id AND t.version=s.task_version AND t.autonomous
             JOIN task_events e ON e.task_id=t.id AND e.version=t.version
             LEFT JOIN LATERAL (
                 SELECT f.id,f.feedback FROM work_inspections f
                 JOIN input_handoff_children h ON h.task_id=f.task_id
                     AND h.employee=f.employee AND h.manager=f.manager
                 WHERE f.task_id=t.id AND f.employee=s.employment_id
                   AND f.feedback_at>=e.occurred_at
                 ORDER BY f.feedback_at DESC,f.id DESC LIMIT 1
             ) i ON true
             WHERE j.id=s.id AND j.id=$1 AND j.employment_id=$2 AND j.steps=$3
               AND j.state='ready' AND j.purpose=$4
               AND NOT EXISTS(SELECT FROM knowledge_sessions k WHERE k.job_id=j.id)
               AND (j.association_event IS NULL OR j.association_event<>i.id)
             RETURNING e.record_id::text AS event,i.id::text AS inspection,
               t.objective,t.criteria,coalesce('阶段检查：'||i.feedback,
                  CASE e.action WHEN 'return' THEN '验收退回：'||e.note
                    WHEN 'iterate' THEN '修改要求：'||e.note
                    WHEN 'requirement_changed' THEN '需求变更：'||e.note
                    WHEN 'block' THEN '阻塞：'||e.note
                    WHEN 'resolve' THEN '阻塞答复：'||e.note END) AS change",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .bind(&job.purpose)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?;
        let Some(row) = row else { return Ok(None) };
        let change = row.get::<Option<&str>, _>("change");
        let objective = row.get::<&str, _>("objective");
        let criteria = row.get::<&str, _>("criteria");
        let query = match change {
            Some(note) => format!("{note:.158}\n{objective:.144}\n{criteria:.80}"),
            None => format!("{objective:.240}\n{criteria:.143}"),
        };
        let mut results = self
            .knowledge(
                job.employment,
                &Knowledge::SemanticSearch {
                    query: query.clone(),
                    offset: 0,
                },
            )
            .await?;
        // The triggering event itself is already visible in the work context.
        let event = row.get::<&str, _>("event");
        let inspection = row.get::<Option<&str>, _>("inspection");
        let items = results["items"].as_array_mut().unwrap();
        items.retain(|item| {
            item["source"] != "work"
                || (item["record"] != event && item["record"].as_str() != inspection)
        });
        items.truncate(10);
        self.check_execution(job).await?;
        Ok((!items.is_empty()).then(|| (query, std::mem::take(items))))
    }

    /// Charge the independent turn even for an empty or malformed answer. The
    /// next work call must still be authorized and within the project budget.
    pub async fn finish_association(
        &self,
        job: &Job,
        input: i64,
        output: i64,
        hints: Vec<Value>,
    ) -> StoreResult<Option<Vec<Value>>> {
        sqlx::query(
            "UPDATE runtime_jobs SET input_tokens=input_tokens+$3,output_tokens=output_tokens+$4
             WHERE id=$1 AND employment_id=$2",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(input)
        .bind(output)
        .execute(self.pool())
        .await
        .map_err(db_error)?;
        // A revision or archival during inference invalidates the old hint.
        sqlx::query_scalar(
            "WITH eligible AS (
                SELECT s.agent_id FROM scoped_runtime_jobs s JOIN job_projects x ON x.id=s.id
                LEFT JOIN project_usage u ON u.project_id=x.project_id
                WHERE s.id=$1 AND s.employment_id=$2 AND s.steps=$3 AND s.state='ready'
                  AND (x.project_id IS NULL OR u.enabled)
             ), visible AS (
                SELECT s.agent_id,hint,n,r.source_id FROM eligible s
                CROSS JOIN jsonb_array_elements($4) WITH ORDINALITY a(hint,n)
                CROSS JOIN LATERAL (
                    SELECT c.source_id FROM personal_semantic_chunks(s.agent_id) c
                    WHERE c.source=hint->>'source' AND c.item @> (hint-'source'-'reason'-'type')
                    LIMIT 1
                ) r
             ), used AS (
                INSERT INTO knowledge_usage(agent_id,revision)
                SELECT DISTINCT agent_id,source_id FROM visible WHERE hint->>'source'='knowledge'
                ORDER BY agent_id,source_id
                ON CONFLICT (agent_id,revision) DO UPDATE
                SET usage_count=knowledge_usage.usage_count+1,last_usage=clock_timestamp()
             )
             SELECT ARRAY(SELECT hint FROM visible ORDER BY n) FROM eligible",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .bind(Value::Array(hints))
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)
    }
}
