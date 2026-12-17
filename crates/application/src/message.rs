//! The runtime binds the actor once. Model arguments never select a sender or inbox.
use crate::ports::{Page, StoreError};
use ai_company_domain::{identity::MessageId, message::Message, EmploymentId};
use async_trait::async_trait;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum MessageError {
    #[error("inactive employment")]
    Inactive,
    #[error("empty message or invalid page size")]
    Invalid,
    #[error("message not found")]
    NotFound,
    #[error(transparent)]
    Store(#[from] StoreError),
}
pub type Result<T> = std::result::Result<T, MessageError>;

#[async_trait]
pub trait MessageStore: Sync {
    async fn send(
        &self,
        sender: EmploymentId,
        recipient: EmploymentId,
        request: Uuid,
        body: &str,
    ) -> Result<MessageId>;
    async fn inbox(
        &self,
        actor: EmploymentId,
        page: Page,
        pending_only: bool,
    ) -> Result<Vec<Message>>;
    async fn acknowledge(&self, actor: EmploymentId, id: MessageId) -> Result<()>;
}

pub struct MessageService<'a> {
    store: &'a dyn MessageStore,
    actor: EmploymentId,
}

impl<'a> MessageService<'a> {
    pub fn new(store: &'a dyn MessageStore, actor: EmploymentId) -> Self {
        Self { store, actor }
    }

    pub async fn send(
        &self,
        recipient: EmploymentId,
        request: Uuid,
        body: &str,
    ) -> Result<MessageId> {
        if body.trim().is_empty() {
            return Err(MessageError::Invalid);
        }
        self.store.send(self.actor, recipient, request, body).await
    }

    pub async fn inbox(&self, page: Page) -> Result<Vec<Message>> {
        self.list(page, false).await
    }

    /// Read the oldest outstanding events without consuming them.
    pub async fn pending(&self, limit: u32) -> Result<Vec<Message>> {
        self.list(Page { offset: 0, limit }, true).await
    }

    async fn list(&self, page: Page, pending_only: bool) -> Result<Vec<Message>> {
        if !(1..=100).contains(&page.limit) {
            return Err(MessageError::Invalid);
        }
        self.store.inbox(self.actor, page, pending_only).await
    }

    pub async fn acknowledge(&self, id: MessageId) -> Result<()> {
        self.store.acknowledge(self.actor, id).await
    }
}
