//! 组织仓储。一次组织变更的读写与审计共用同一事务，出错时回滚。

use ai_company_domain::{
    Agent, AgentId, Company, Department, DepartmentId, DomainError, Employment, EmploymentId,
    EmploymentStatus, HumanId, Position, PositionId,
};
use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("company is not initialized")]
    NotInitialized,
    #[error("organization lock unavailable")]
    LockUnavailable,
    #[error("idempotency key already used with different input")]
    IdempotencyConflict,
    #[error("request transaction already consumed")]
    MissingTransaction,
    #[error("company already exists")]
    CompanyExists,
    #[error("root department already exists")]
    RootDepartmentConflict,
    #[error("active root leader already exists")]
    RootLeaderConflict,
    #[error("agent already has an unended employment")]
    EmploymentConflict,
    #[error("resource changed or no longer exists")]
    StaleVersion,
    #[error("constraint violation: {0}")]
    Constraint(String),
    #[error(transparent)]
    Invalid(#[from] DomainError),
    #[error("database operation failed")]
    Database(#[source] Box<dyn std::error::Error + Send + Sync>),
}

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Debug, Clone, Copy)]
pub enum Actor {
    Human(HumanId),
    Agent(AgentId),
    System,
}

pub struct AuditRecord {
    pub id: Uuid,
    pub occurred_at: chrono::DateTime<chrono::Utc>,
    pub entry: AuditEntry,
}

pub struct AuditEntry {
    pub actor: Actor,
    pub action: String,
    pub target_type: String,
    pub target_id: Uuid,
    pub before: Option<Value>,
    pub after: Option<Value>,
    pub reason: Option<String>,
    pub request_id: Uuid,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EmploymentFilter {
    pub agent_id: Option<AgentId>,
    pub department_id: Option<DepartmentId>,
    pub position_id: Option<PositionId>,
    pub status: Option<EmploymentStatus>,
}

#[derive(Clone, Copy, Debug)]
pub struct Page {
    pub offset: u32,
    pub limit: u32,
}

#[async_trait]
pub trait OrganizationStore: Send + Sync {
    type Transaction: OrganizationTransaction;

    /// 锁定唯一公司行直至事务结束。尚未初始化时通过唯一索引串行化创建。
    async fn begin(&self) -> StoreResult<Self::Transaction>;
    fn request_id(&self) -> Uuid {
        Uuid::new_v4()
    }
    async fn finish(&self, tx: Self::Transaction) -> StoreResult<()> {
        tx.commit().await
    }
}

#[async_trait]
pub trait OrganizationTransaction: crate::approval::ApprovalRepository + Send + Sized {
    async fn valid_owner(&mut self, principal: Principal) -> StoreResult<bool>;
    async fn active_human(&mut self, id: HumanId) -> StoreResult<bool>;
    async fn company(&mut self) -> StoreResult<Option<Company>>;
    async fn insert_company(&mut self, value: &Company) -> StoreResult<Company>;
    async fn update_company(&mut self, value: &Company) -> StoreResult<Company>;

    async fn agent(&mut self, id: AgentId) -> StoreResult<Option<Agent>>;
    async fn insert_agent(&mut self, value: &Agent) -> StoreResult<Agent>;
    async fn update_agent(&mut self, value: &Agent) -> StoreResult<Agent>;

    async fn departments(&mut self) -> StoreResult<Vec<Department>>;
    async fn department_in_use(&mut self, id: DepartmentId) -> StoreResult<bool>;
    async fn department(&mut self, id: DepartmentId) -> StoreResult<Option<Department>>;
    async fn insert_department(&mut self, value: &Department) -> StoreResult<Department>;
    async fn update_department(&mut self, value: &Department) -> StoreResult<Department>;

    async fn positions(&mut self) -> StoreResult<Vec<Position>>;
    async fn position_in_use(&mut self, id: PositionId) -> StoreResult<bool>;
    async fn position(&mut self, id: PositionId) -> StoreResult<Option<Position>>;
    async fn insert_position(&mut self, value: &Position) -> StoreResult<Position>;
    async fn update_position(&mut self, value: &Position) -> StoreResult<Position>;

    async fn agents(&mut self, filter: EmploymentFilter, page: Page) -> StoreResult<Vec<Agent>>;
    async fn employment_history(
        &mut self,
        filter: EmploymentFilter,
        page: Page,
    ) -> StoreResult<Vec<Employment>>;
    async fn current_employment(&mut self, agent: AgentId) -> StoreResult<Option<Employment>>;
    async fn counts(&mut self) -> StoreResult<OrganizationCounts>;
    async fn current_agents(&mut self) -> StoreResult<Vec<Agent>>;
    async fn unended_employments(&mut self) -> StoreResult<Vec<Employment>>;
    async fn active_root(&mut self) -> StoreResult<Option<EmploymentId>>;
    async fn has_reports(&mut self, manager: EmploymentId) -> StoreResult<bool>;
    async fn employment(&mut self, id: EmploymentId) -> StoreResult<Option<Employment>>;
    async fn insert_employment(&mut self, value: &Employment) -> StoreResult<Employment>;
    async fn update_employment(&mut self, value: &Employment) -> StoreResult<Employment>;

    async fn reserve(
        &mut self,
        principal: HumanId,
        request: &crate::request::WriteRequest,
    ) -> StoreResult<Option<crate::request::SavedResponse>>;
    async fn complete(
        &mut self,
        principal: HumanId,
        key: &str,
        response: &crate::request::SavedResponse,
    ) -> StoreResult<()>;
    async fn audits(&mut self, page: Page) -> StoreResult<Vec<AuditRecord>>;
    async fn append_audit(&mut self, entry: &AuditEntry) -> StoreResult<()>;
    async fn issue_employee_token(
        &mut self,
        owner: HumanId,
        request_id: Uuid,
        employment: EmploymentId,
        ttl_seconds: i64,
    ) -> StoreResult<Option<String>>;
    async fn revoke_employee_tokens(
        &mut self,
        owner: HumanId,
        request_id: Uuid,
        employment: EmploymentId,
    ) -> StoreResult<bool>;
    async fn hiring_requests(
        &mut self,
        status: Option<crate::employee::HiringRequestStatus>,
        page: Page,
    ) -> StoreResult<Vec<crate::employee::HiringRequest>>;
    async fn resolve_hiring_request(
        &mut self,
        owner: HumanId,
        id: Uuid,
        expected: i32,
        status: crate::employee::HiringRequestStatus,
        request_id: Uuid,
    ) -> Result<crate::employee::HiringRequest, crate::employee::EmployeeToolError>;
    async fn commit(self) -> StoreResult<()>;
    async fn rollback(self) -> StoreResult<()>;
}

#[derive(Debug, Clone, Copy)]
pub struct Principal {
    pub human: HumanId,
    pub credential: Uuid,
    pub owner: bool,
}

#[async_trait]
pub trait CredentialStore: Send + Sync {
    async fn authenticate(&self, token: &str) -> StoreResult<Option<Principal>>;
}
#[derive(Debug)]
pub struct OrganizationCounts {
    pub departments: i64,
    pub positions: i64,
    pub employees: i64,
    pub active: i64,
    pub suspended: i64,
    pub ended: i64,
    pub pending: i64,
    pub leader: Option<String>,
}
