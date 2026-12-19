use crate::{repository::db_error, Database};
use ai_company_application::{
    calendar::{CalendarError, CalendarStore, Result},
    ports::StoreError,
};
use ai_company_domain::{calendar::WorkPolicy, task::Participant, EmploymentId, HumanId};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{postgres::PgRow, Postgres, Row, Transaction};
use uuid::Uuid;

pub(super) fn decode(row: PgRow) -> WorkPolicy {
    WorkPolicy {
        version: row.get("version"),
        weekdays: row.get("weekdays"),
        holidays: row.get("holidays"),
        extra_days: row.get("extra_days"),
        report_at: row.get("report_at"),
    }
}

async fn owner_company(tx: &mut Transaction<'_, Postgres>, owner: HumanId) -> Result<Uuid> {
    sqlx::query_scalar(
        "SELECT c.id FROM companies c JOIN human_principals h ON h.id=c.owner_id
        WHERE h.id=$1 AND h.status='active' AND c.status='active' FOR SHARE",
    )
    .bind(owner.into_uuid())
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or(CalendarError::Forbidden)
}

#[async_trait]
impl CalendarStore for Database {
    async fn policy(&self, actor: Participant) -> Result<WorkPolicy> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        match actor {
            Participant::Human(h) => {
                owner_company(&mut tx, h).await?;
            }
            Participant::Employee(e) => {
                sqlx::query("SELECT id FROM employments WHERE id=$1 AND status='active' FOR SHARE")
                    .bind(e.into_uuid())
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_error)?
                    .ok_or(CalendarError::Forbidden)?;
            }
        }
        let row = sqlx::query("SELECT * FROM work_policy")
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(decode(row))
    }

    async fn update_policy(&self, owner: HumanId, p: WorkPolicy) -> Result<WorkPolicy> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let company = owner_company(&mut tx, owner).await?;
        let row = sqlx::query(
            "UPDATE work_policy SET weekdays=$1,holidays=$2,extra_days=$3,
            report_at=$4,version=version+1 WHERE version=$5 RETURNING *",
        )
        .bind(p.weekdays)
        .bind(p.holidays)
        .bind(p.extra_days)
        .bind(p.report_at)
        .bind(p.version)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(StoreError::StaleVersion)?;
        sqlx::query("INSERT INTO audit_records(actor_type,actor_human_id,action,target_type,target_id,after)
            SELECT 'human',$1,'work_policy.update','company',$2,to_jsonb(p) FROM work_policy p")
            .bind(owner.into_uuid()).bind(company).execute(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(decode(row))
    }

    async fn schedule_reports(&self, now: DateTime<Utc>) -> Result<u64> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let policy = decode(
            sqlx::query("SELECT * FROM work_policy FOR SHARE")
                .fetch_one(&mut *tx)
                .await
                .map_err(db_error)?,
        );
        let count = if let Some((day, due)) = policy.due(now) {
            sqlx::query(
                "INSERT INTO daily_report_reminders(employment_id,work_date,due_at,policy_version)
                SELECT id,$1,$2,$3 FROM employments WHERE status='active' AND joined_at <= $4
                ON CONFLICT DO NOTHING",
            )
            .bind(day)
            .bind(due)
            .bind(policy.version)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected()
        } else {
            0
        };
        tx.commit().await.map_err(db_error)?;
        Ok(count)
    }

    async fn reminder(&self, actor: EmploymentId, day: NaiveDate) -> Result<Option<DateTime<Utc>>> {
        sqlx::query_scalar(
            "SELECT r.due_at FROM employments e LEFT JOIN daily_report_reminders r
            ON r.employment_id=e.id AND r.work_date=$2 WHERE e.id=$1 AND e.status='active'",
        )
        .bind(actor.into_uuid())
        .bind(day)
        .fetch_optional(self.pool())
        .await
        .map_err(db_error)?
        .ok_or(CalendarError::Forbidden)
    }
}
