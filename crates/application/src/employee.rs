//! Trusted runtime / auth layer binds `EmploymentId` per request; never from model arguments.
use crate::ports::{Page, StoreError, StoreResult};
use ai_company_domain::{
    identity::TaskId, AgentId, DepartmentId, EmploymentId, HumanId, PositionId,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Copy)]
pub struct EmployeePrincipal {
    pub agent: AgentId,
    pub employment: EmploymentId,
    pub credential: Uuid,
}

#[derive(Debug, Error)]
pub enum EmployeeToolError {
    #[error("inactive or unauthorized participant")]
    Forbidden,
    #[error("employment or resource not found")]
    NotFound,
    #[error("invalid input")]
    Invalid,
    #[error("resource changed or already resolved")]
    Conflict,
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub type Result<T> = std::result::Result<T, EmployeeToolError>;

#[async_trait]
pub trait EmployeeCredentialStore: Send + Sync {
    async fn authenticate_employee(&self, token: &str) -> StoreResult<Option<EmployeePrincipal>>;
    async fn issue_employee_token(
        &self,
        owner: HumanId,
        employment: EmploymentId,
        ttl_seconds: i64,
    ) -> Result<String>;
    async fn revoke_employee_tokens(&self, owner: HumanId, employment: EmploymentId) -> Result<()>;
}

#[derive(Debug, Clone)]
pub struct Colleague {
    pub employment_id: EmploymentId,
    pub agent_id: AgentId,
    pub name: String,
    pub department_id: DepartmentId,
    pub department: String,
    pub position_id: PositionId,
    pub position: String,
    pub manager_employment_id: Option<EmploymentId>,
    pub is_direct_report: bool,
    pub is_manager: bool,
}

#[async_trait]
pub trait RosterStore: Send + Sync {
    async fn roster(&self, actor: EmploymentId) -> Result<Vec<Colleague>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HiringRequestStatus {
    Pending,
    Dismissed,
    Fulfilled,
}

impl HiringRequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dismissed => "dismissed",
            Self::Fulfilled => "fulfilled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "dismissed" => Some(Self::Dismissed),
            "fulfilled" => Some(Self::Fulfilled),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HiringRequest {
    pub id: Uuid,
    pub requester_employment_id: Option<EmploymentId>,
    pub owner_id: Option<Uuid>,
    pub lead_department_id: Option<Uuid>,
    pub candidate_name: Option<String>,
    pub related_task_id: Option<TaskId>,
    pub requesting_department_id: Option<Uuid>,
    pub origin: String,
    pub responsibilities: Option<String>,
    pub role_title: String,
    pub skills_required: String,
    pub reason: String,
    pub status: HiringRequestStatus,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeadershipSeat {
    pub id: Uuid,
    pub dept: Uuid,
    pub position: Uuid,
    pub name: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoundingPlan {
    pub seats: Vec<LeadershipSeat>,
}

impl FoundingPlan {
    pub fn valid(&self) -> bool {
        let mut ids = std::collections::HashSet::new();
        let mut departments = std::collections::HashSet::new();
        let mut positions = std::collections::HashSet::new();
        !self.seats.is_empty()
            && self.seats.iter().all(|s| {
                ids.insert(s.id)
                    && departments.insert(s.dept)
                    && positions.insert(s.position)
                    && !s.name.trim().is_empty()
                    && !s.name.contains('\0')
            })
    }
}

#[async_trait]
pub trait FoundingStore: Send + Sync {
    async fn reserve_leadership(&self, owner: HumanId, plan: FoundingPlan) -> Result<()>;
}

#[derive(serde::Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RoleDefinition {
    pub role_title: String,
    pub responsibilities: String,
    pub skills_required: String,
    pub reason: String,
}

impl RoleDefinition {
    pub fn valid(&self) -> bool {
        [
            &self.role_title,
            &self.responsibilities,
            &self.skills_required,
            &self.reason,
        ]
        .iter()
        .all(|s| !s.trim().is_empty() && !s.contains('\0'))
    }
}

pub struct HiringRequestDraft<'a> {
    pub responsibilities: Option<&'a str>,
    pub key: Option<&'a str>,
    pub related_task_id: Option<TaskId>,
    pub role_title: &'a str,
    pub skills_required: &'a str,
    pub reason: &'a str,
}

#[async_trait]
pub trait HiringRequestStore: Send + Sync {
    async fn submit_hiring_request(
        &self,
        actor: EmploymentId,
        draft: HiringRequestDraft<'_>,
    ) -> Result<HiringRequest>;
    async fn list_hiring_requests(
        &self,
        owner: HumanId,
        status: Option<HiringRequestStatus>,
        page: Page,
    ) -> Result<Vec<HiringRequest>>;
    async fn list_employee_hiring_requests(
        &self,
        actor: EmploymentId,
        page: Page,
    ) -> Result<Vec<HiringRequest>>;
    async fn resolve_hiring_request(
        &self,
        owner: HumanId,
        id: Uuid,
        expected: i32,
        status: HiringRequestStatus,
    ) -> Result<HiringRequest>;
}

pub struct HiringRequestService<'a> {
    store: &'a dyn HiringRequestStore,
}

impl<'a> HiringRequestService<'a> {
    pub fn new(store: &'a dyn HiringRequestStore) -> Self {
        Self { store }
    }

    pub async fn submit(
        &self,
        actor: EmploymentId,
        draft: HiringRequestDraft<'_>,
    ) -> Result<HiringRequest> {
        if draft
            .responsibilities
            .is_some_and(|s| s.trim().is_empty() || s.contains('\0'))
            || draft.role_title.trim().is_empty()
            || draft.skills_required.trim().is_empty()
            || draft.reason.trim().is_empty()
        {
            return Err(EmployeeToolError::Invalid);
        }
        self.store.submit_hiring_request(actor, draft).await
    }

    pub async fn list_for_owner(
        &self,
        owner: HumanId,
        status: Option<HiringRequestStatus>,
        page: Page,
    ) -> Result<Vec<HiringRequest>> {
        if !(1..=200).contains(&page.limit) {
            return Err(EmployeeToolError::Invalid);
        }
        self.store.list_hiring_requests(owner, status, page).await
    }

    pub async fn list_for_employee(
        &self,
        actor: EmploymentId,
        page: Page,
    ) -> Result<Vec<HiringRequest>> {
        if !(1..=200).contains(&page.limit) {
            return Err(EmployeeToolError::Invalid);
        }
        self.store.list_employee_hiring_requests(actor, page).await
    }

    pub async fn resolve(
        &self,
        owner: HumanId,
        id: Uuid,
        expected: i32,
        status: HiringRequestStatus,
    ) -> Result<HiringRequest> {
        if expected <= 0 || status == HiringRequestStatus::Pending {
            return Err(EmployeeToolError::Invalid);
        }
        self.store
            .resolve_hiring_request(owner, id, expected, status)
            .await
    }
}
