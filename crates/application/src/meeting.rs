use crate::ports::StoreError;
use ai_company_domain::EmploymentId;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

pub const GAP: Duration = Duration::minutes(5);
pub const KICKOFF_DURATION: Duration = Duration::minutes(15);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Booking {
    pub kind: String,
    pub topic: String,
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub invitees: Vec<Uuid>,
}

impl Booking {
    pub fn participants(&self, host: EmploymentId) -> Result<Vec<Uuid>> {
        let mut ids = self.invitees.clone();
        ids.push(host.into_uuid());
        ids.sort_unstable();
        if self.topic.trim().is_empty()
            || self.starts_at >= self.ends_at
            || !matches!(
                self.kind.as_str(),
                "coordination" | "delivery" | "ad_hoc" | "kickoff"
            )
            || self.invitees.is_empty()
            || ids.windows(2).any(|w| w[0] == w[1])
        {
            return Err(MeetingError::Invalid);
        }
        Ok(ids)
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    Accept,
    Decline,
    Cancel,
}

#[derive(Debug, Error)]
pub enum MeetingError {
    #[error("invalid meeting")]
    Invalid,
    #[error("meeting unavailable")]
    Forbidden,
    #[error("meeting conflicts with existing reservation or has started")]
    Conflict,
    #[error(transparent)]
    Store(#[from] StoreError),
}
pub type Result<T> = std::result::Result<T, MeetingError>;

#[async_trait]
pub trait MeetingStore: Send + Sync {
    async fn book(&self, host: EmploymentId, booking: Booking) -> Result<Uuid>;
    async fn meetings(&self, actor: EmploymentId) -> Result<Value>;
    async fn respond(&self, actor: EmploymentId, id: Uuid, response: Response) -> Result<()>;
}
