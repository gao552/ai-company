//! HTTP 请求内复用一份组织事务。业务失败时直接丢弃事务，成功响应与审计一并提交。
use crate::{
    organization::{OrganizationError, OrganizationService},
    ports::{OrganizationStore, OrganizationTransaction, Principal, StoreError, StoreResult},
};
use ai_company_domain::HumanId;
use async_trait::async_trait;
use std::sync::Mutex;
use uuid::Uuid;

pub struct WriteRequest {
    pub key: String,
    pub method: String,
    pub path: String,
    pub hash: [u8; 32],
}

pub struct SavedResponse {
    pub status: i32,
    pub body: serde_json::Value,
}

pub struct RequestStore<T> {
    tx: Mutex<Option<T>>,
    human: HumanId,
    request_id: Uuid,
}

impl<T: OrganizationTransaction> RequestStore<T> {
    pub async fn start(
        mut tx: T,
        principal: Principal,
        id: Uuid,
        write: Option<&WriteRequest>,
    ) -> Result<Result<Self, SavedResponse>, OrganizationError> {
        if !principal.owner
            || !tx.valid_owner(principal).await?
            || tx
                .company()
                .await?
                .is_some_and(|c| c.owner_id != principal.human)
        {
            return Err(OrganizationError::Forbidden);
        }
        if let Some(req) = write {
            if let Some(saved) = tx.reserve(principal.human, req).await? {
                tx.commit().await?;
                return Ok(Err(saved));
            }
        }
        Ok(Ok(Self::from_transaction(tx, principal.human, id)))
    }

    pub(crate) fn from_transaction(tx: T, human: HumanId, request_id: Uuid) -> Self {
        Self {
            tx: Mutex::new(Some(tx)),
            human,
            request_id,
        }
    }

    pub fn service(&self) -> OrganizationService<'_, Self> {
        OrganizationService::new(self, self.human)
    }

    pub fn human_id(&self) -> HumanId {
        self.human
    }

    pub async fn commit(&self, write: Option<(&str, &SavedResponse)>) -> StoreResult<()> {
        let mut tx = self.begin().await?;
        if let Some((key, response)) = write {
            tx.complete(self.human, key, response).await?;
        }
        tx.commit().await
    }
}

#[async_trait]
impl<T: OrganizationTransaction> OrganizationStore for RequestStore<T> {
    type Transaction = T;
    async fn begin(&self) -> StoreResult<T> {
        self.tx
            .lock()
            .unwrap()
            .take()
            .ok_or(StoreError::MissingTransaction)
    }
    fn request_id(&self) -> Uuid {
        self.request_id
    }
    async fn finish(&self, tx: T) -> StoreResult<()> {
        *self.tx.lock().unwrap() = Some(tx);
        Ok(())
    }
}
