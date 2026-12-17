use crate::ports::{Page, StoreResult};
use ai_company_domain::{
    approval::{ApprovalId, PolicyId, Progress, Status},
    HumanId,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use uuid::Uuid;

pub struct Policy {
    pub id: PolicyId,
    pub name: String,
    pub action: String,
    pub required: bool,
    pub steps: Vec<String>,
    pub version: i32,
}
impl Policy {
    pub fn snapshot(&self) -> Value {
        json!({"id":self.id.to_string(),"name":self.name,"action":self.action,"required":self.required,
            "steps":self.steps,"version":self.version,"reviewer":"company_owner"})
    }
}

pub struct Application {
    pub id: ApprovalId,
    pub title: String,
    pub reason: String,
    pub payload: Value,
    pub applicant: HumanId,
}

pub struct Review {
    pub id: ApprovalId,
    pub applicant: HumanId,
    pub reviewer: HumanId,
    pub progress: Progress,
    pub version: i32,
    pub action: String,
    pub payload: Value,
}

pub fn status_name(s: Status) -> &'static str {
    use Status::*;
    match s {
        Pending => "pending",
        Approved => "approved",
        Rejected => "rejected",
        Withdrawn => "withdrawn",
        Cancelled => "cancelled",
        Executing => "executing",
        Executed => "executed",
        Failed => "failed",
    }
}

pub struct Event<'a> {
    pub actor: HumanId,
    pub request_id: Uuid,
    pub name: &'static str,
    pub comment: &'a str,
}

#[async_trait]
pub trait ApprovalRepository: Send {
    async fn apply(
        &mut self,
        execution: crate::organization::Execution,
    ) -> Result<Value, crate::organization::OrganizationError>;
    async fn policy(&mut self, action: &str) -> StoreResult<Option<Policy>>;
    async fn policies(&mut self) -> StoreResult<Vec<Policy>>;
    async fn save_policy(&mut self, p: &Policy) -> StoreResult<Policy>;
    async fn submit(&mut self, app: &Application, p: &Policy, event: Event<'_>) -> StoreResult<()>;
    async fn review(&mut self, id: ApprovalId) -> StoreResult<Option<Review>>;
    async fn advance(
        &mut self,
        old: &Review,
        next: Progress,
        event: Event<'_>,
        result: Option<Value>,
    ) -> StoreResult<()>;
    async fn detail(&mut self, id: ApprovalId) -> StoreResult<Option<Value>>;
    async fn requests(&mut self, status: Option<&str>, page: Page) -> StoreResult<Vec<Value>>;
}
