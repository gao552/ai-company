//! Reconcile persisted state after each scheduler wake, including server restarts.
use crate::{repository::db_error, Database};
use ai_company_application::{
    ports::{StoreError, StoreResult},
    runtime::{RuntimeStore, Work},
    task::{Result, TaskError, TaskService},
};
use ai_company_domain::{
    identity::TaskId,
    task::{Action, Participant},
    EmploymentId,
};
use sqlx::Row;
use uuid::Uuid;

impl Database {
    pub async fn advance_deliveries(&self) -> StoreResult<()> {
        self.schedule_meetings().await?;
        let rows = sqlx::query("SELECT * FROM autonomous_actions")
            .fetch_all(self.pool())
            .await
            .map_err(db_error)?;
        for row in rows {
            let id = row.get::<Uuid, _>("id");
            let version = row.get("version");
            let actor = EmploymentId::from_uuid(row.get("actor"));
            let purpose = row.get("purpose");
            let result = self
                .advance_delivery(
                    TaskId::from_uuid(id),
                    version,
                    actor,
                    purpose,
                    row.get("progress"),
                )
                .await;
            match result {
                Ok(()) | Err(TaskError::Store(StoreError::StaleVersion)) => {}
                Err(TaskError::Store(e)) => return Err(e),
                Err(e) => {
                    // Keep an invalid delivery available for inspection without resubmitting on every tick.
                    if let Some(job) = row.get::<Option<Uuid>, _>("job") {
                        sqlx::query(
                            "UPDATE runtime_jobs SET state='failed' WHERE id=$1 AND state='done'",
                        )
                        .bind(job)
                        .execute(self.pool())
                        .await
                        .map_err(db_error)?;
                    }
                    tracing::warn!(%id,version,purpose,error=%e,"autonomous task transition refused");
                }
            }
        }
        Ok(())
    }

    async fn advance_delivery(
        &self,
        id: TaskId,
        version: i32,
        actor: EmploymentId,
        purpose: &str,
        progress: Option<&str>,
    ) -> Result<()> {
        let svc = TaskService::new(self, Participant::Employee(actor));
        let action = match purpose {
            "accept" => Action::Accept,
            "minutes" => Action::RecordKickoff(progress.unwrap().to_owned()),
            _ if progress.is_none() => {
                let work = match purpose {
                    "kickoff" => Work::Kickoff(id),
                    "plan" => Work::Plan(id),
                    "execute" => Work::Execute(id),
                    "review" => Work::Review(id),
                    "integrate" => Work::Integrate(id),
                    _ => unreachable!(),
                };
                self.enqueue(actor, work).await?;
                return Ok(());
            }
            _ => {
                let mut data: serde_json::Value =
                    serde_json::from_str(progress.unwrap()).map_err(|_| TaskError::Invalid)?;
                let summary = data["progress"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or(TaskError::Invalid)?
                    .to_owned();
                if purpose == "review" {
                    match data["action"].as_str() {
                        Some("approve") => Action::Approve,
                        Some("return") => Action::Return(summary),
                        _ => return Err(TaskError::Invalid),
                    }
                } else {
                    let outputs = serde_json::from_value(data["outputs"].take())
                        .map_err(|_| TaskError::Invalid)?;
                    svc.submit(id, version, summary, outputs).await?;
                    return Ok(());
                }
            }
        };
        svc.change(id, version, action).await?;
        Ok(())
    }
}
