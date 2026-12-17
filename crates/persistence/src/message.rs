use crate::{repository::db_error, Database};
use ai_company_application::{
    message::{MessageError, MessageStore, Result},
    ports::{Page, StoreError},
};
use ai_company_domain::{identity::MessageId, message::Message, EmploymentId};
use async_trait::async_trait;
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

async fn require_active(tx: &mut Transaction<'_, Postgres>, actor: EmploymentId) -> Result<()> {
    sqlx::query("SELECT id FROM employments WHERE id=$1 AND status='active' FOR SHARE")
        .bind(actor.into_uuid())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or(MessageError::Inactive)?;
    Ok(())
}

#[async_trait]
impl MessageStore for Database {
    async fn send(
        &self,
        sender: EmploymentId,
        recipient: EmploymentId,
        request: Uuid,
        body: &str,
    ) -> Result<MessageId> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        require_active(&mut tx, sender).await?;
        require_active(&mut tx, recipient).await?;
        let inserted = sqlx::query_scalar(
            "INSERT INTO employee_messages(sender_id,recipient_id,request_id,body)
            VALUES ($1,$2,$3,$4) ON CONFLICT (sender_id,request_id) DO NOTHING RETURNING id",
        )
        .bind(sender.into_uuid())
        .bind(recipient.into_uuid())
        .bind(request)
        .bind(body)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
        let id = match inserted {
            Some(id) => id,
            None => sqlx::query_scalar(
                "SELECT id FROM employee_messages
                WHERE sender_id=$1 AND recipient_id=$2 AND request_id=$3 AND body=$4",
            )
            .bind(sender.into_uuid())
            .bind(recipient.into_uuid())
            .bind(request)
            .bind(body)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .ok_or(StoreError::IdempotencyConflict)?,
        };
        tx.commit().await.map_err(db_error)?;
        Ok(MessageId::from_uuid(id))
    }

    async fn inbox(
        &self,
        actor: EmploymentId,
        page: Page,
        pending_only: bool,
    ) -> Result<Vec<Message>> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        require_active(&mut tx, actor).await?;
        let sql = if pending_only {
            "SELECT * FROM employee_messages WHERE recipient_id=$1 AND acknowledged_at IS NULL
             ORDER BY sent_at,id LIMIT $2 OFFSET $3"
        } else {
            "SELECT * FROM employee_messages WHERE recipient_id=$1
             ORDER BY sent_at DESC,id DESC LIMIT $2 OFFSET $3"
        };
        let rows = sqlx::query(sql)
            .bind(actor.into_uuid())
            .bind(i64::from(page.limit))
            .bind(i64::from(page.offset))
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(rows
            .into_iter()
            .map(|row| Message {
                id: MessageId::from_uuid(row.get("id")),
                sender: EmploymentId::from_uuid(row.get("sender_id")),
                recipient: actor,
                body: row.get("body"),
                sent_at: row.get("sent_at"),
                acknowledged_at: row.get("acknowledged_at"),
            })
            .collect())
    }

    async fn acknowledge(&self, actor: EmploymentId, id: MessageId) -> Result<()> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        require_active(&mut tx, actor).await?;
        let updated=sqlx::query("UPDATE employee_messages SET acknowledged_at=COALESCE(acknowledged_at,clock_timestamp())
            WHERE recipient_id=$1 AND id=$2")
            .bind(actor.into_uuid()).bind(id.into_uuid()).execute(&mut *tx).await.map_err(db_error)?;
        if updated.rows_affected() == 0 {
            return Err(MessageError::NotFound);
        }
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}
