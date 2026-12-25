//! A project appointment never changes employment, company permissions or reporting lines.
use crate::employee::Result;
use ai_company_domain::{task::Participant, HumanId};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NewProject {
    pub id: Uuid,
    pub name: String,
    pub lead: Uuid,
    #[serde(default)]
    pub members: Vec<Uuid>,
}

impl NewProject {
    pub fn valid(&self) -> bool {
        label(&self.name) && !self.members.contains(&self.lead) && distinct(&self.members)
    }
}

fn distinct(ids: &[Uuid]) -> bool {
    ids.iter().collect::<HashSet<_>>().len() == ids.len()
}

fn label(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 200 && !s.chars().any(char::is_control)
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    Assign {
        employee: Uuid,
        reports_to: Option<Uuid>,
        support_minutes: Option<u32>,
    },
    Invite {
        employee: Uuid,
        reports_to: Option<Uuid>,
        support_minutes: Option<u32>,
    },
    Accept,
    Decline,
    Leave,
    Remove {
        employee: Uuid,
    },
    Access {
        material: Uuid,
        expected: i32,
        audience: Audience,
    },
    Archive,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Audience {
    Team,
    Named { employees: Vec<Uuid> },
}

impl Change {
    pub fn valid(&self) -> bool {
        match self {
            Self::Assign {
                employee,
                reports_to,
                support_minutes,
            }
            | Self::Invite {
                employee,
                reports_to,
                support_minutes,
            } => Some(*employee) != *reports_to && *support_minutes != Some(0),
            Self::Access {
                expected, audience, ..
            } => {
                *expected > 0
                    && match audience {
                        Audience::Team => true,
                        Audience::Named { employees } => distinct(employees),
                    }
            }
            _ => true,
        }
    }
}

/// Every revision pins immutable uploaded bytes. None is the team audience,
/// while an explicit list limits access to named appointments and the publisher.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Publication {
    pub title: String,
    #[serde(default)]
    pub category: String,
    pub material: Uuid,
    pub readers: Option<Vec<Uuid>>,
    pub document: Option<Uuid>,
    #[serde(default)]
    pub expected: i32,
}

impl Publication {
    pub fn valid(&self) -> bool {
        label(&self.title)
            && (self.category.is_empty() || label(&self.category))
            && self.readers.as_ref().is_none_or(|ids| distinct(ids))
            && matches!(
                (self.document, self.expected),
                (None, 0) | (Some(_), 1..=i32::MAX)
            )
    }
}

/// Incremental work is scoped to an existing parent. The assignee and input
/// references pass through the same validation as the initial delegation.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraWork {
    pub employee: Uuid,
    pub objective: String,
    #[serde(default)]
    pub criteria: String,
    pub brief: crate::context::TaskBrief,
    #[serde(default)]
    pub dependencies: Vec<Uuid>,
    #[serde(default)]
    pub bindings: Vec<crate::delivery::Binding>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputReplacement {
    Owner {
        value: Value,
    },
    Binding {
        source: Uuid,
        output: String,
        required_at: String,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputUpdate {
    pub task_id: Uuid,
    pub expected: i32,
    pub input: String,
    pub replacement: InputReplacement,
    pub reason: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessDecision {
    pub job: Uuid,
    pub step: i64,
    pub approve: bool,
    pub material: Option<Uuid>,
    pub note: String,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Iteration {
    Dependency {
        task_id: Uuid,
        expected: i32,
        prerequisite: Uuid,
        required: bool,
        reason: String,
    },
    ReplaceInput(InputUpdate),
    DecideAccess(AccessDecision),
    Verify {
        task_id: Uuid,
        version: i32,
        report: crate::delivery::Verification,
    },
    Append {
        parent: Uuid,
        expected: i32,
        work: Box<ExtraWork>,
    },
    Reopen {
        parent: Uuid,
        expected: i32,
        task_id: Uuid,
        reason: String,
        #[serde(default)]
        affected: Vec<Uuid>,
    },
    Report {
        task_id: Uuid,
        description: String,
    },
    Resolve {
        issue: Uuid,
        note: String,
    },
    Revision {
        root: Uuid,
        expected: i32,
        objective: String,
        criteria: String,
        requirement: crate::context::Requirement,
        brief: crate::context::TaskBrief,
        reason: String,
    },
    Restore {
        current: Uuid,
        stage: Uuid,
        reason: String,
    },
}

/// Approval authority comes exclusively from a published rule. A professional
/// judgment can report missing evidence without requiring an owner's signature.
pub fn hold_basis(policy: &Value, cause: Option<&str>, rule: &str) -> Option<String> {
    let revision = policy["revision"].as_i64()?;
    let label = match cause? {
        "approval" if !rule.is_empty() => {
            let by = policy["approvals"].get(rule)?.as_str()?;
            return Some(format!("【制度第{revision}版 · {rule} · {by}】"));
        }
        "input" => "缺少输入",
        "quality" => "质量证据",
        "access" => "权限缺口",
        "other" => "实际障碍",
        _ => return None,
    };
    rule.is_empty().then(|| format!("【{label}】"))
}

/// Only the owner publishes compulsory approvals. Empty means none added by this policy.
pub fn valid_policy(notice: &str, approvals: &std::collections::BTreeMap<String, String>) -> bool {
    let valid =
        |s: &str, limit| !s.trim().is_empty() && !s.contains('\0') && s.chars().count() <= limit;
    valid(notice, 2400)
        && approvals.len() <= 32
        && approvals.iter().all(|(key, value)| {
            valid(key, 80)
                && valid(value, 160)
                && key.trim() == key
                && !key.contains(['|', '\n', '\r'])
                && !value.contains(['|', '\n', '\r'])
        })
}

/// Owner-side controls for automatic dispatch. These never approve work or
/// advance a meeting on behalf of a participant.
#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    PublishPolicy {
        expected: i32,
        notice: String,
        approvals: std::collections::BTreeMap<String, String>,
    },
    Configure {
        expected: i32,
        paused: bool,
        slots: Option<i32>,
        token_limit: Option<i64>,
        idle_minutes: i32,
    },
    Retry {
        job: Uuid,
        step: i64,
    },
    ConfirmRecovery {
        job: Uuid,
        step: i64,
        attempt: Uuid,
        note: String,
    },
}

#[async_trait]
pub trait ProjectStore: Send + Sync {
    async fn operations(
        &self,
        owner: HumanId,
        id: Uuid,
        command: Option<Operation>,
    ) -> Result<Value>;
    async fn iteration(&self, actor: Participant, id: Uuid, command: Iteration) -> Result<Value>;
    async fn create_project(&self, owner: HumanId, input: NewProject) -> Result<Uuid>;
    async fn projects(&self, actor: Participant) -> Result<Value>;
    async fn project(&self, actor: Participant, id: Uuid) -> Result<Value>;
    async fn change_project(&self, actor: Participant, id: Uuid, change: Change) -> Result<()>;
    async fn publish_material(
        &self,
        actor: Participant,
        id: Uuid,
        input: Publication,
    ) -> Result<Value>;
    async fn acknowledge_material(
        &self,
        actor: Participant,
        id: Uuid,
        material: Uuid,
    ) -> Result<()>;
}
