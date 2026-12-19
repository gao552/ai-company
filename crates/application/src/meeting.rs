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
    End,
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

pub use crate::action::Coordination;

/// A chair must supply an actual open question to request another round.
/// Additional model fields cannot alter the reservation or schedule a new one.
pub fn dialogue_reply(phase: &str, raw: &str) -> Option<Value> {
    let result: Value = serde_json::from_str(raw).ok()?;
    let valid = |s: &&str| !s.trim().is_empty() && !s.contains('\0');
    let progress = result["progress"].as_str().filter(valid)?;
    let mut action = result["action"].as_str()?;
    match (phase, action) {
        ("invite", "accept" | "decline")
        | ("speak", "done" | "resolved")
        | ("chair", "done" | "end") => {}
        ("chair", "continue") => {
            if let Some(question) = result["question"].as_str().filter(valid) {
                return Some(
                    serde_json::json!({"action":action,"progress":progress,"question":question}),
                );
            }
            action = "done";
        }
        _ => return None,
    }
    Some(serde_json::json!({"action":action,"progress":progress}))
}

pub fn new_question(question: &str, prior: &[String]) -> bool {
    let normalize = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };
    let key = normalize(question);
    !key.is_empty() && !prior.iter().any(|other| normalize(other) == key)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_new_question_can_open_another_round() {
        let reply =
            dialogue_reply("chair", r#"{"action":"continue","progress":"结论已明确"}"#).unwrap();
        assert_eq!(reply["action"], "done");
        assert!(!new_question("统计 口径？", &["统计口径?".to_owned()]));
        assert!(!new_question(" ？！", &[]));
        assert!(new_question("截止日期？", &["统计口径".to_owned()]));
        let reply = dialogue_reply(
            "chair",
            r#"{"action":"done","progress":"已经解决","follow_up_minutes":5}"#,
        )
        .unwrap();
        assert!(reply.get("follow_up_minutes").is_none());
        assert!(
            dialogue_reply("speak", r#"{"action":"continue","progress":"要求续会"}"#).is_none()
        );
    }
}
