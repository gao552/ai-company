//! Public company duties and individual initiative are independent schedules.
use crate::employee::Result;
use ai_company_domain::{EmploymentId, HumanId};
use async_trait::async_trait;
use chrono::NaiveTime;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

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
    async fn update_work_profile(
        &self,
        owner: HumanId,
        actor: EmploymentId,
        input: ProfileUpdate,
    ) -> Result<Value>;
}
