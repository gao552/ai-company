use crate::{repository::db_error, Database};
use ai_company_application::{
    delivery::{is_reference_value, Outputs},
    ports::StoreResult,
    runtime::Job,
    task::{Result, TaskError},
};
use serde_json::{json, Value};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

impl Database {
    pub(super) async fn freeze_outputs(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        id: Uuid,
        outputs: &Outputs,
    ) -> Result<Value> {
        if !outputs.values().any(is_reference_value) {
            return Ok(json!({}));
        }
        let store = self.outputs.clone().ok_or(TaskError::Invalid)?;
        let (project, employee, workspace): (Option<Uuid>, Option<Uuid>, Option<Value>) = sqlx::query_as(
            "SELECT t.project_id,t.assignee,to_jsonb(f) FROM tasks t LEFT JOIN employee_folders f
            ON f.project_id=t.project_id AND f.employee=t.assignee WHERE t.id=$1",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        let employee = employee.ok_or(TaskError::Invalid)?;
        // A manager forwarding an approved, unchanged result reuses its frozen
        // bytes even if the originating department has since moved its branch.
        let pinned: Value = sqlx::query_scalar(
            "SELECT coalesce(jsonb_object_agg(o.value->>'commit',s.snapshots->o.key),'{}')
            FROM tasks c JOIN latest_submission l ON l.task_id=c.id
            JOIN task_submissions s ON s.task_id=c.id AND s.version=l.version
            CROSS JOIN LATERAL jsonb_each(s.outputs) o
            WHERE c.parent_id=$1 AND c.state='completed' AND o.value->>'ref_type'='git_ref'
                AND s.snapshots->o.key->>'ref_type'='manifest'",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await
        .map_err(db_error)?;
        let refs: Vec<_> = outputs
            .iter()
            .filter(|(_, v)| is_reference_value(v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        tokio::task::spawn_blocking(move || {
            let mut frozen = json!({});
            for (key, reference) in refs {
                let input = if reference["ref_type"] == "git_ref" {
                    reference["commit"]
                        .as_str()
                        .and_then(|sha| pinned.get(sha))
                        .unwrap_or(&reference)
                } else {
                    &reference
                };
                let snapshot = store
                    .freeze_submission(
                        project,
                        workspace.as_ref().unwrap_or(&Value::Null),
                        id,
                        employee,
                        &key,
                        input,
                    )
                    .ok_or(TaskError::Invalid)?;
                frozen[key] = snapshot;
            }
            Ok(frozen)
        })
        .await
        .map_err(|_| TaskError::Invalid)?
    }

    /// Only the current assignee's live execution or integration step can
    /// publish project Git output. Job text and coordination confer no scope.
    pub async fn git_output_scope(&self, job: &Job) -> StoreResult<Option<(Uuid, Uuid)>> {
        sqlx::query_as(
            "SELECT t.project_id,t.id FROM scoped_runtime_jobs j JOIN tasks t ON t.id=j.task_id
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready'
              AND j.purpose=$4 AND j.purpose IN ('execute','integrate')
              AND t.assignee=j.employment_id AND t.project_id IS NOT NULL",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .bind(&job.purpose)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)
    }

    /// A frozen return is readable only by the same live seat. A reviewer
    /// receives an availability flag, never another worker's private session.
    pub async fn rework_inputs(&self, job: &Job, epoch: &str) -> StoreResult<Value> {
        sqlx::query_scalar(
            "SELECT coalesce(returned_inputs(t.id,$5),'{}'::jsonb)
            FROM scoped_runtime_jobs j JOIN tasks t ON t.id=j.task_id AND t.version=j.task_version
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready'
            AND j.purpose=$4 AND j.purpose IN ('execute','integrate') AND t.assignee=$2",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .bind(&job.purpose)
        .bind(epoch)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)
        .map(|v| v.unwrap_or_else(|| json!({})))
    }

    /// Only the lead of the next round sees the previous stage's snapshots.
    pub async fn stage_inputs(&self, job: &Job) -> StoreResult<Value> {
        sqlx::query_scalar(
            "SELECT f.snapshots FROM scoped_runtime_jobs j JOIN tasks t ON t.id=j.task_id
            JOIN latest_submission s ON s.task_id=t.base_stage
            JOIN task_submissions f ON f.task_id=s.task_id AND f.version=s.version
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready'
            AND t.assignee=$2 AND j.purpose IN ('integrate','execute')",
        )
        .bind(job.id)
        .bind(job.employment.into_uuid())
        .bind(job.steps)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)
        .map(|v| v.unwrap_or_else(|| json!({})))
    }

    /// Select only the approved inputs for this job, never arbitrary hashes
    /// encountered in a note or an employee's private working copy.
    pub async fn pinned_git_inputs(&self, job: &Job) -> StoreResult<Value> {
        sqlx::query_scalar("WITH work AS (
            SELECT j.task_id id,j.purpose FROM scoped_runtime_jobs j
            WHERE j.id=$1 AND j.employment_id=$2 AND j.steps=$3 AND j.state='ready'
        ), permitted AS (
            SELECT r.source,r.output_name FROM work w JOIN effective_inputs r ON r.target=w.id
            WHERE r.value IS NOT NULL AND (r.required_at IN ('execute','delivery','reference') OR w.purpose='integrate'
                OR (w.purpose='execute' AND r.required_at='integrate' AND r.kind='git_ref'
                    AND NOT EXISTS(SELECT FROM tasks child WHERE child.parent_id=w.task_id)))
            UNION SELECT t.id,k FROM work w JOIN tasks t ON t.parent_id=w.id
              JOIN latest_submission s ON s.task_id=t.id CROSS JOIN LATERAL jsonb_object_keys(s.outputs) k
              WHERE w.purpose='integrate' AND t.state='completed'
        )
        SELECT coalesce(jsonb_object_agg(s.outputs->p.output_name->>'commit',f.snapshots->p.output_name),'{}')
        FROM permitted p JOIN latest_submission s ON s.task_id=p.source
        JOIN task_submissions f ON f.task_id=s.task_id AND f.version=s.version
        WHERE s.outputs->p.output_name->>'ref_type'='git_ref'
            AND f.snapshots->p.output_name->>'ref_type'='manifest'")
        .bind(job.id).bind(job.employment.into_uuid()).bind(job.steps).fetch_one(self.pool()).await.map_err(db_error)
    }
}
