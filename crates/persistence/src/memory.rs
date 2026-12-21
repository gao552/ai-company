use crate::{repository::db_error, Database};
use ai_company_application::memory::{Draft, Lookup, MemoryError, MemoryStore, Result};
use ai_company_domain::{
    identity::MemoryId,
    memory::{Layer, Memory, Retire},
    EmploymentId,
};
use async_trait::async_trait;
use sqlx::{Postgres, QueryBuilder, Row, Transaction};
use uuid::Uuid;

impl Database {
    // Hold the employment stable until this operation commits, including reads.
    pub(super) async fn memory_tx(
        &self,
        actor: EmploymentId,
    ) -> Result<(Transaction<'_, Postgres>, Uuid)> {
        let mut tx = self.pool().begin().await.map_err(db_error)?;
        let owner = sqlx::query_scalar(
            "SELECT agent_id FROM employments WHERE id=$1 AND status='active' FOR SHARE",
        )
        .bind(actor.into_uuid())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(MemoryError::Inactive)?;
        Ok((tx, owner))
    }
}

#[async_trait]
impl MemoryStore for Database {
    async fn save(&self, actor: EmploymentId, draft: Draft<'_>) -> Result<Memory> {
        let (mut tx, owner) = self.memory_tx(actor).await?;
        let Draft {
            layer,
            key,
            content,
            sources,
            expected,
        } = draft;
        if expected > 0 {
            let updated = sqlx::query(
                "UPDATE memory_entries SET status='superseded'
                WHERE agent_id=$1 AND layer=$2 AND entry_key=$3 AND version=$4 AND status='active'",
            )
            .bind(owner)
            .bind(layer.name())
            .bind(key)
            .bind(expected)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
            if updated.rows_affected() != 1 {
                return Err(MemoryError::Conflict);
            }
        }
        let row = sqlx::query(
            "INSERT INTO memory_entries(agent_id,layer,entry_key,content,version)
            VALUES ($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING RETURNING id,created_at",
        )
        .bind(owner)
        .bind(layer.name())
        .bind(key)
        .bind(content)
        .bind(expected + 1)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .ok_or(MemoryError::Conflict)?;
        let id: Uuid = row.get("id");
        if let Some(source_layer) = layer.source() {
            let ids: Vec<_> = sources.iter().map(|s| s.into_uuid()).collect();
            let links = sqlx::query(
                "INSERT INTO memory_sources(agent_id,entry_id,source_id)
                SELECT agent_id,$2,id FROM memory_entries
                WHERE agent_id=$1 AND layer=$3 AND id=ANY($4) AND status='active' FOR SHARE",
            )
            .bind(owner)
            .bind(id)
            .bind(source_layer.name())
            .bind(&ids)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
            if links.rows_affected() != ids.len() as u64 {
                return Err(MemoryError::Invalid);
            }
        }
        tx.commit().await.map_err(db_error)?;
        Ok(Memory {
            id: MemoryId::from_uuid(id),
            layer,
            key: key.into(),
            content: content.into(),
            version: expected + 1,
            sources: sources.to_vec(),
            created_at: row.get("created_at"),
        })
    }

    async fn lookup(&self, actor: EmploymentId, query: Lookup<'_>) -> Result<Vec<Memory>> {
        let (mut tx, owner) = self.memory_tx(actor).await?;
        let mut q=QueryBuilder::<Postgres>::new("SELECT e.*, ARRAY(
            SELECT source_id FROM memory_sources WHERE agent_id=e.agent_id AND entry_id=e.id ORDER BY source_id
            ) AS sources FROM memory_entries e WHERE e.agent_id=");
        q.push_bind(owner);
        match query {
            Lookup::Revision(id) => {
                q.push(" AND title IS NULL AND status <> 'forgotten' AND id=")
                    .push_bind(id.into_uuid());
            }
            Lookup::Current(layer, key) => {
                q.push(" AND status='active' AND layer=")
                    .push_bind(layer.name())
                    .push(" AND entry_key=")
                    .push_bind(key);
            }
            Lookup::Search(layer, keyword, limit) => {
                q.push(" AND status='active' AND layer=")
                    .push_bind(layer.name())
                    .push(" AND (strpos(lower(entry_key),lower(")
                    .push_bind(keyword)
                    .push("))>0 OR strpos(lower(content),lower(")
                    .push_bind(keyword)
                    .push("))>0) ORDER BY created_at DESC,id LIMIT ")
                    .push_bind(limit);
            }
        }
        let rows = q.build().fetch_all(&mut *tx).await.map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(rows
            .into_iter()
            .map(|row| Memory {
                id: MemoryId::from_uuid(row.get("id")),
                layer: match row.get::<&str, _>("layer") {
                    "experience" => Layer::Experience,
                    "atom" => Layer::Atom,
                    "scene" => Layer::Scene,
                    "profile" => Layer::Profile,
                    "work" => Layer::Work,
                    _ => unreachable!("memory_entries layer constraint"),
                },
                key: row.get("entry_key"),
                content: row.get("content"),
                version: row.get("version"),
                created_at: row.get("created_at"),
                sources: row
                    .get::<Vec<Uuid>, _>("sources")
                    .into_iter()
                    .map(MemoryId::from_uuid)
                    .collect(),
            })
            .collect())
    }

    async fn retire(&self, actor: EmploymentId, id: MemoryId, action: Retire) -> Result<()> {
        let (mut tx, owner) = self.memory_tx(actor).await?;
        let status = match action {
            Retire::Archive => "archived",
            Retire::Forget => "forgotten",
        };
        let changed = sqlx::query(
            "UPDATE memory_entries SET status=$3
            WHERE agent_id=$1 AND id=$2 AND status='active' AND title IS NULL",
        )
        .bind(owner)
        .bind(id.into_uuid())
        .bind(status)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        if changed.rows_affected() != 1 {
            return Err(MemoryError::Conflict);
        }
        tx.commit().await.map_err(db_error)?;
        Ok(())
    }
}
