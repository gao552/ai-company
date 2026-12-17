use crate::{identity::MessageId, EmploymentId};
use chrono::{DateTime, Utc};

pub struct Message {
    pub id: MessageId,
    pub sender: EmploymentId,
    pub recipient: EmploymentId,
    pub body: String,
    pub sent_at: DateTime<Utc>,
    pub acknowledged_at: Option<DateTime<Utc>>,
}
