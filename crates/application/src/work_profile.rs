//! Employee introductions are independent of company duties and personal schedules.
use crate::employee::Result;
use ai_company_domain::{EmploymentId, HumanId};
use async_trait::async_trait;
use chrono::NaiveTime;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

/// Empty text withdraws a previously shared self-description.
pub fn valid_introduction(expected: i32, introduction: &str) -> bool {
    (0..i32::MAX).contains(&expected)
        && !introduction.contains('\0')
        && introduction.trim().chars().count() <= 320
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pattern {
    pub version: i32,
    pub cadence: String,
    pub local_time: String,
    pub description: String,
    pub automatic: bool,
}

impl Pattern {
    pub fn time(&self, position: bool) -> Option<NaiveTime> {
        if self.version < 0
            || self.description.contains('\0')
            || !matches!(
                self.cadence.as_str(),
                "off" | "daily" | "workdays" | "weekly"
            )
            || (position && self.cadence != "off" && self.description.trim().is_empty())
        {
            return None;
        }
        NaiveTime::parse_from_str(&self.local_time, "%H:%M").ok()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileUpdate {
    pub position_id: Uuid,
    pub duty: Pattern,
    pub initiative: Pattern,
}

#[async_trait]
pub trait ProfileStore: Send + Sync {
    async fn work_profile(&self, actor: EmploymentId) -> Result<Value>;
    async fn update_introduction(
        &self,
        actor: EmploymentId,
        expected: i32,
        introduction: &str,
    ) -> Result<i32>;
    async fn update_work_profile(
        &self,
        owner: HumanId,
        actor: EmploymentId,
        input: ProfileUpdate,
    ) -> Result<Value>;
}
