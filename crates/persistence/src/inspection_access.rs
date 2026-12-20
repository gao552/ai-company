//! The direct employee interface uses the same authorization, immutable
//! snapshots and feedback as the scheduled model actions.
use crate::{inspection, repository::db_error, Database};
use ai_company_application::{
    employee::{EmployeeToolError as Error, Result},
    inspection::{InspectionStore, OpenInspection},
    ports::StoreError,
};
use ai_company_domain::EmploymentId;
use async_trait::async_trait;
use serde_json::{json, Value};
use uuid::Uuid;

fn map_error(error: StoreError) -> Error {
    match error {
        StoreError::Constraint(_) => Error::Invalid,
        StoreError::StaleVersion => Error::Conflict,
        e => Error::Store(e),
    }
}

#[async_trait]
impl InspectionStore for Database {
    async fn inspectable_work(&self, manager: EmploymentId, offset: u32) -> Result<Value> {
        let mut tasks: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object('task_id',c.task_id,'parent',c.parent_id,
                'employee',c.employee,'objective',left(c.objective,200),'state',c.state,
                'snapshots',ARRAY(SELECT jsonb_build_object('snapshot',s.id,'version',s.version,
                    'task_version',s.task_version,'created_at',s.created_at,'requested',s.requested)
                    FROM visible_work_snapshots s WHERE s.task_id=c.task_id AND s.manager=c.manager
                    AND s.employee=c.employee ORDER BY s.version DESC LIMIT 8))
             FROM input_handoff_children c WHERE c.manager=$1 AND c.state IN ('working','blocked')
             ORDER BY c.task_id LIMIT 21 OFFSET $2",
        )
        .bind(manager.into_uuid())
        .bind(i64::from(offset))
        .fetch_all(self.pool())
        .await
        .map_err(db_error)?;
        let more = tasks.len() > 20;
        tasks.truncate(20);
        Ok(json!({"tasks":tasks,"offset":offset,"has_more":more}))
    }

    async fn inspect_work(&self, manager: EmploymentId, input: OpenInspection) -> Result<Value> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let actor = manager.into_uuid();
        let opened = inspection::inspect(&mut tx, actor, None, input.task_id, input.snapshot)
            .await
            .map_err(map_error)?;
        let reply =
            if let Some(id) = opened {
                sqlx::query_scalar(
                "SELECT jsonb_build_object('inspection',i.id,'snapshot',s.id,'task_id',s.task_id,
                     'employee',s.employee,'objective',s.objective,'criteria',s.criteria,
                     'version',s.version,'task_version',s.task_version,'question',s.question,
                     'outputs',s.outputs,'created_at',s.created_at,'feedback',i.feedback)
                 FROM work_inspections i JOIN visible_work_snapshots s
                     ON s.id=i.snapshot AND s.manager=i.manager AND s.employee=i.employee
                 WHERE i.id=$1 AND i.manager=$2 AND i.task_id=$3",
            )
            .bind(id).bind(actor).bind(input.task_id)
            .fetch_optional(&mut *tx).await.map_err(db_error)?.ok_or(Error::Conflict)?
            } else {
                json!({"task_id":input.task_id,"snapshot":null,"requested":true})
            };
        tx.commit().await.map_err(db_error)?;
        Ok(reply)
    }

    async fn inspection_feedback(
        &self,
        manager: EmploymentId,
        inspection: Uuid,
        feedback: &str,
    ) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        inspection::feedback(&mut tx, manager.into_uuid(), inspection, feedback)
            .await
            .map_err(map_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}
