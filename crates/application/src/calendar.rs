use crate::ports::StoreError;
use ai_company_domain::{calendar::WorkPolicy, task::Participant, EmploymentId, HumanId};
use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CalendarError {
    #[error("unauthorized calendar operation")]
    Forbidden,
    #[error("invalid weekdays or conflicting calendar exceptions")]
    Invalid,
    #[error(transparent)]
    Store(#[from] StoreError),
}
pub type Result<T> = std::result::Result<T, CalendarError>;

#[async_trait]
pub trait CalendarStore: Sync {
    async fn policy(&self, actor: Participant) -> Result<WorkPolicy>;
    async fn update_policy(&self, owner: HumanId, policy: WorkPolicy) -> Result<WorkPolicy>;
    /// Internal scheduler entry point. Never expose the clock as a model argument.
    async fn schedule_reports(&self, now: DateTime<Utc>) -> Result<u64>;
    async fn reminder(&self, actor: EmploymentId, day: NaiveDate) -> Result<Option<DateTime<Utc>>>;
}

pub struct CalendarService<'a> {
    store: &'a dyn CalendarStore,
    actor: Participant,
}
impl<'a> CalendarService<'a> {
    pub fn new(store: &'a dyn CalendarStore, actor: Participant) -> Self {
        Self { store, actor }
    }
    pub async fn policy(&self) -> Result<WorkPolicy> {
        self.store.policy(self.actor).await
    }
    pub async fn update(&self, policy: WorkPolicy) -> Result<WorkPolicy> {
        let Participant::Human(owner) = self.actor else {
            return Err(CalendarError::Forbidden);
        };
        if !policy.valid() {
            return Err(CalendarError::Invalid);
        }
        self.store.update_policy(owner, policy).await
    }
    pub async fn reminder(&self, day: NaiveDate) -> Result<Option<DateTime<Utc>>> {
        let Participant::Employee(employee) = self.actor else {
            return Err(CalendarError::Forbidden);
        };
        self.store.reminder(employee, day).await
    }
}
