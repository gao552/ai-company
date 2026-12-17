use crate::{
    repository::{db_error, PgOrganization},
    Database,
};
use ai_company_application::{
    organization::OrganizationError,
    ports::{
        CredentialStore, OrganizationStore, OrganizationTransaction, Principal, StoreError,
        StoreResult,
    },
    request::RequestStore,
};
use ai_company_domain::HumanId;
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

async fn issue(tx: &mut Transaction<'_, Postgres>, owner: Uuid) -> Result<String, sqlx::Error> {
    let mut random = [0u8; 32];
    OsRng.fill_bytes(&mut random);
    let token = hex::encode(random);
    sqlx::query(
        "INSERT INTO human_credentials(human_id,credential_type,secret_hash,expires_at)
        VALUES ($1,'bearer_token',$2,clock_timestamp()+interval '90 days')",
    )
    .bind(owner)
    .bind(digest(&token))
    .execute(&mut **tx)
    .await?;
    Ok(token)
}

impl Database {
    /// 仅供本地管理命令调用，明文只在签发时返回一次。
    pub async fn init_owner(&self, name: &str) -> Result<String, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let id = sqlx::query_scalar(
            "INSERT INTO human_principals(display_name,is_owner) VALUES ($1,true) RETURNING id",
        )
        .bind(name.trim())
        .fetch_one(&mut *tx)
        .await?;
        let token = issue(&mut tx, id).await?;
        tx.commit().await?;
        Ok(token)
    }

    pub async fn revoke_owner_tokens(&self) -> Result<(), sqlx::Error> {
        self.replace_tokens(false).await?;
        Ok(())
    }

    pub async fn rotate_owner_token(&self) -> Result<String, sqlx::Error> {
        self.replace_tokens(true)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    async fn replace_tokens(&self, rotate: bool) -> Result<Option<String>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let id:Uuid=sqlx::query_scalar("SELECT id FROM human_principals WHERE is_owner AND (NOT $1 OR status='active') FOR UPDATE")
          .bind(rotate).fetch_one(&mut *tx).await?;
        sqlx::query(
            "UPDATE human_credentials SET revoked_at=clock_timestamp()
            WHERE human_id=$1 AND credential_type='bearer_token' AND revoked_at IS NULL",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        let token = if rotate {
            Some(issue(&mut tx, id).await?)
        } else {
            None
        };
        tx.commit().await?;
        Ok(token)
    }
}

#[async_trait::async_trait]
impl CredentialStore for Database {
    async fn authenticate(&self, token: &str) -> StoreResult<Option<Principal>> {
        let row: Option<(Uuid, Uuid, bool)> = sqlx::query_as(
            "SELECT h.id,c.id,h.is_owner FROM human_credentials c
             JOIN human_principals h ON h.id=c.human_id
             WHERE credential_type='bearer_token' AND c.secret_hash=$1 AND c.revoked_at IS NULL
             AND (c.expires_at IS NULL OR c.expires_at>clock_timestamp()) AND h.status='active'",
        )
        .bind(digest(token))
        .fetch_optional(&self.pool)
        .await
        .map_err(super::repository::db_error)?;
        Ok(row.map(|(id, credential, owner)| Principal {
            human: HumanId::from_uuid(id),
            credential,
            owner,
        }))
    }
}

impl Database {
    pub async fn is_demo_database(&self) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT right(current_database(),5)='_demo'")
            .fetch_one(&self.pool)
            .await
    }

    /// 空库初始化的凭证、示例公司和审计在同一个事务内提交。
    pub async fn begin_demo(
        &self,
    ) -> Result<Option<(RequestStore<PgOrganization<'static>>, String)>, OrganizationError> {
        if !self.is_demo_database().await.map_err(db_error)? {
            return Err(OrganizationError::Forbidden);
        }
        let mut tx = self.begin().await?;
        if tx.company().await?.is_some() {
            return Ok(None);
        }
        let empty: bool = sqlx::query_scalar(
            "SELECT NOT (EXISTS(SELECT FROM human_principals)
           OR EXISTS(SELECT FROM agents) OR EXISTS(SELECT FROM departments) OR EXISTS(SELECT FROM positions)
           OR EXISTS(SELECT FROM audit_records) OR EXISTS(SELECT FROM approval_policies)
           OR EXISTS(SELECT FROM api_idempotency_keys))",
        )
           .fetch_one(&mut *tx.tx).await.map_err(db_error)?;
        if !empty {
            return Err(StoreError::Constraint("demo requires an empty database".into()).into());
        }
        let owner: Uuid = sqlx::query_scalar(
            "INSERT INTO human_principals(display_name,is_owner) VALUES ('演示所有者',true) RETURNING id",
        )
            .fetch_one(&mut *tx.tx).await.map_err(db_error)?;
        let token = issue(&mut tx.tx, owner).await.map_err(db_error)?;
        let credential = sqlx::query_scalar("SELECT id FROM human_credentials WHERE human_id=$1")
            .bind(owner)
            .fetch_one(&mut *tx.tx)
            .await
            .map_err(db_error)?;
        let user = Principal {
            human: HumanId::from_uuid(owner),
            credential,
            owner: true,
        };
        let store = RequestStore::start(tx, user, Uuid::new_v4(), None)
            .await?
            .map_err(|_| StoreError::MissingTransaction)?;
        Ok(Some((store, token)))
    }
}
