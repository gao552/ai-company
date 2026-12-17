//! Only trusted runtime code binds the employment. Never take it from model arguments.
use crate::ports::StoreError;
use ai_company_domain::{
    identity::MemoryId,
    memory::{Layer, Memory, Retire},
    EmploymentId,
};
use async_trait::async_trait;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum MemoryError {
    #[error("inactive employment")]
    Inactive,
    #[error("invalid memory or sources")]
    Invalid,
    #[error("memory missing or changed")]
    Conflict,
    #[error(transparent)]
    Store(#[from] StoreError),
}
pub type Result<T> = std::result::Result<T, MemoryError>;

pub struct Draft<'a> {
    pub layer: Layer,
    pub key: &'a str,
    pub content: &'a str,
    pub sources: &'a [MemoryId],
    /// Zero creates a new entry. Updates require the latest version.
    pub expected: i32,
}

pub enum Lookup<'a> {
    Current(Layer, &'a str),
    Revision(MemoryId),
    Search(Layer, &'a str, i64),
}

#[async_trait]
pub trait MemoryStore: Sync {
    async fn save(&self, actor: EmploymentId, draft: Draft<'_>) -> Result<Memory>;
    async fn lookup(&self, actor: EmploymentId, query: Lookup<'_>) -> Result<Vec<Memory>>;
    async fn retire(&self, actor: EmploymentId, id: MemoryId, action: Retire) -> Result<()>;
}

pub struct MemoryService<'a> {
    store: &'a dyn MemoryStore,
    actor: EmploymentId,
}

impl<'a> MemoryService<'a> {
    pub fn new(store: &'a dyn MemoryStore, actor: EmploymentId) -> Self {
        Self { store, actor }
    }

    pub async fn save(&self, draft: Draft<'_>) -> Result<Memory> {
        if draft.key.trim().is_empty()
            || draft.content.trim().is_empty()
            || draft.expected < 0
            || draft.expected == i32::MAX
            || (draft.layer == Layer::Experience && draft.expected != 0)
            || (draft.layer == Layer::Profile && draft.key != "profile")
            || draft.layer.source().is_some() == draft.sources.is_empty()
        {
            return Err(MemoryError::Invalid);
        }
        self.store.save(self.actor, draft).await
    }

    pub async fn current(&self, layer: Layer, key: &str) -> Result<Option<Memory>> {
        Ok(self
            .store
            .lookup(self.actor, Lookup::Current(layer, key))
            .await?
            .pop())
    }

    /// Explicit provenance lookup includes archived and superseded revisions.
    pub async fn revision(&self, id: MemoryId) -> Result<Option<Memory>> {
        Ok(self
            .store
            .lookup(self.actor, Lookup::Revision(id))
            .await?
            .pop())
    }

    pub async fn search(&self, layer: Layer, keyword: &str, limit: i64) -> Result<Vec<Memory>> {
        if !(1..=100).contains(&limit) {
            return Err(MemoryError::Invalid);
        }
        self.store
            .lookup(self.actor, Lookup::Search(layer, keyword, limit))
            .await
    }

    pub async fn retire(&self, id: MemoryId, action: Retire) -> Result<()> {
        self.store.retire(self.actor, id, action).await
    }
}
