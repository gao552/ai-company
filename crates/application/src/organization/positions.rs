use super::{editable, name, OrganizationError, OrganizationService, Result};
use crate::ports::{OrganizationStore, OrganizationTransaction};
use ai_company_domain::{EntityStatus, Position, PositionId};
use chrono::Utc;
use serde_json::{json, Value};

pub(super) fn snapshot(p: &Position) -> Value {
    json!({"id":p.id.to_string(),"title":p.title,"responsibilities":p.responsibilities,
        "status":if p.status.is_active(){"active"}else{"archived"},"version":p.version})
}

async fn get(tx: &mut impl OrganizationTransaction, id: PositionId) -> Result<Position> {
    tx.position(id)
        .await?
        .ok_or(OrganizationError::PositionNotFound)
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn position(&self, id: PositionId) -> Result<Position> {
        let (mut tx, _) = self.owner_transaction().await?;
        let item = get(&mut tx, id).await?;
        self.store.finish(tx).await?;
        Ok(item)
    }

    pub async fn positions(&self) -> Result<Vec<Position>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let all = tx.positions().await?;
        self.store.finish(tx).await?;
        Ok(all)
    }

    pub async fn create_position(
        &self,
        title: &str,
        responsibilities: Vec<String>,
    ) -> Result<Position> {
        let (mut tx, _) = self.owner_transaction().await?;
        let now = Utc::now();
        let item = tx
            .insert_position(&Position {
                id: PositionId::generate(),
                title: name(title)?,
                responsibilities,
                status: EntityStatus::Active,
                version: 1,
                created_at: now,
                updated_at: now,
            })
            .await?;
        self.record(
            tx,
            "position.created",
            "position",
            item.id.into_uuid(),
            None,
            snapshot(&item),
        )
        .await?;
        Ok(item)
    }

    pub async fn update_position(
        &self,
        id: PositionId,
        version: i32,
        title: &str,
        responsibilities: Vec<String>,
    ) -> Result<Position> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut item = get(&mut tx, id).await?;
        editable(item.status, item.version, version)?;
        let before = snapshot(&item);
        item.title = name(title)?;
        item.responsibilities = responsibilities;
        let saved = tx.update_position(&item).await?;
        self.record(
            tx,
            "position.updated",
            "position",
            id.into_uuid(),
            Some(before),
            snapshot(&saved),
        )
        .await?;
        Ok(saved)
    }

    pub async fn archive_position(&self, id: PositionId, version: i32) -> Result<Position> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut item = get(&mut tx, id).await?;
        editable(item.status, item.version, version)?;
        if tx.position_in_use(id).await? {
            return Err(OrganizationError::ArchiveBlocked);
        }
        let before = snapshot(&item);
        item.status = EntityStatus::Archived;
        let saved = tx.update_position(&item).await?;
        self.record(
            tx,
            "position.archived",
            "position",
            id.into_uuid(),
            Some(before),
            snapshot(&saved),
        )
        .await?;
        Ok(saved)
    }
}
