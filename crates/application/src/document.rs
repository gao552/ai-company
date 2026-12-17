//! Bind the caller from a trusted identity context, never from tool arguments.
use crate::ports::StoreError;
use ai_company_domain::{
    document::{Audience, Document, DocumentHeader},
    identity::DocumentId,
    EmploymentId, HumanId,
};
use async_trait::async_trait;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DocumentError {
    #[error("active company owner required")]
    Forbidden,
    #[error("invalid document or audience")]
    Invalid,
    #[error(transparent)]
    Store(#[from] StoreError),
}
pub type Result<T> = std::result::Result<T, DocumentError>;

#[derive(Clone, Copy)]
pub enum Reader {
    Owner(HumanId),
    Employee(EmploymentId),
}

pub struct Draft<'a> {
    pub title: &'a str,
    pub content: &'a str,
    pub audience: Audience,
}

pub enum Change<'a> {
    Publish(Draft<'a>),
    Revise(DocumentId, i32, Draft<'a>),
    Withdraw(DocumentId, i32),
}

#[async_trait]
pub trait DocumentStore: Sync {
    async fn change(&self, owner: HumanId, change: Change<'_>) -> Result<DocumentHeader>;
    async fn catalog(&self, reader: Reader) -> Result<Vec<DocumentHeader>>;
    async fn read(&self, reader: Reader, id: DocumentId) -> Result<Option<Document>>;
}

pub struct DocumentService<'a> {
    store: &'a dyn DocumentStore,
    reader: Reader,
}

impl<'a> DocumentService<'a> {
    pub fn new(store: &'a dyn DocumentStore, reader: Reader) -> Self {
        Self { store, reader }
    }

    pub async fn change(&self, change: Change<'_>) -> Result<DocumentHeader> {
        let Reader::Owner(owner) = self.reader else {
            return Err(DocumentError::Forbidden);
        };
        if let Change::Publish(draft) | Change::Revise(_, _, draft) = &change {
            if draft.title.trim().is_empty() || draft.content.trim().is_empty() {
                return Err(DocumentError::Invalid);
            }
        }
        self.store.change(owner, change).await
    }

    pub async fn catalog(&self) -> Result<Vec<DocumentHeader>> {
        self.store.catalog(self.reader).await
    }

    pub async fn read(&self, id: DocumentId) -> Result<Option<Document>> {
        self.store.read(self.reader, id).await
    }
}
