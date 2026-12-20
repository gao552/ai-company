//! Personal reminders and work sessions. No model or transport is required.
use crate::employee::Result;
use ai_company_domain::{EmploymentId, HumanId};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Copy, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Message,
    Progress,
}

impl Trigger {
    pub fn name(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Progress => "progress",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewPlan {
    pub request_id: Uuid,
    pub title: String,
    pub task_id: Option<Uuid>,
    pub due_at: Option<DateTime<Utc>>,
    pub wake_on: Option<Trigger>,
    #[serde(default)]
    pub automatic: bool,
}

impl NewPlan {
    pub fn valid(&self) -> bool {
        !self.title.trim().is_empty()
            && !self.title.contains('\0')
            && (self.due_at.is_some() || self.wake_on.is_some())
            && (self.task_id.is_some() || !matches!(self.wake_on, Some(Trigger::Progress)))
    }
}

/// The worker requests a relative alarm without guessing wall clock time.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowUp {
    #[serde(default)]
    pub personal: bool,
    pub title: String,
    pub after_minutes: Option<u16>,
    pub wake_on: Option<Trigger>,
}

impl FollowUp {
    pub fn valid(&self, has_task: bool) -> bool {
        !self.title.trim().is_empty()
            && !self.title.contains('\0')
            && self.after_minutes != Some(0)
            && (self.after_minutes.is_some() || self.wake_on.is_some())
            && ((has_task && !self.personal) || !matches!(self.wake_on, Some(Trigger::Progress)))
    }
    pub fn into_plan(self, task_id: Option<Uuid>) -> Option<NewPlan> {
        if !self.valid(task_id.is_some()) {
            return None;
        }
        let task_id = if self.personal { None } else { task_id };
        let plan = NewPlan {
            request_id: Uuid::new_v4(),
            task_id,
            title: self.title,
            due_at: self
                .after_minutes
                .map(|m| Utc::now() + Duration::minutes(m.into())),
            wake_on: self.wake_on,
            automatic: true,
        };
        plan.valid().then_some(plan)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanAction {
    Idle,
    Cancel,
    Complete,
    Retry,
}

/// Request an opinion without creating a delivery task or reserving a meeting.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consultation {
    pub source: Uuid,
    pub topic: String,
    pub recipients: Vec<Uuid>,
    #[serde(default)]
    pub materials: Vec<Uuid>,
    #[serde(default)]
    pub allow_sharing: bool,
}

impl Consultation {
    pub fn valid(&self) -> bool {
        !self.topic.trim().is_empty()
            && !self.topic.contains('\0')
            && !self.recipients.is_empty()
            && self
                .recipients
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                == self.recipients.len()
            && crate::material::valid_ids(&self.materials)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpeningResearch {
    pub source: Uuid,
    pub topic: String,
    pub recipients: Vec<Uuid>,
    #[serde(default)]
    pub materials: Vec<Uuid>,
    #[serde(default)]
    pub web: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResearchControl {
    Pause,
    Resume,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlPreparation {
    pub source: Uuid,
    pub id: Uuid,
    pub step: i64,
    pub action: ResearchControl,
}

#[async_trait]
pub trait AgendaStore: Send + Sync {
    async fn prepare(&self, owner: HumanId, input: OpeningResearch) -> Result<Vec<Uuid>>;
    async fn control_preparation(&self, owner: HumanId, input: ControlPreparation) -> Result<()>;
    async fn consult(&self, owner: HumanId, input: Consultation) -> Result<Vec<Uuid>>;
    async fn consultations(&self, owner: HumanId, source: Uuid) -> Result<Value>;
    async fn close_consultations(&self, owner: HumanId, source: Uuid) -> Result<()>;
    async fn create_plan(&self, actor: EmploymentId, plan: NewPlan) -> Result<Uuid>;
    async fn agenda(&self, actor: EmploymentId) -> Result<Value>;
    async fn act_on_plan(
        &self,
        actor: EmploymentId,
        id: Uuid,
        action: PlanAction,
        note: Option<String>,
    ) -> Result<()>;
}
