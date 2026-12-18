use crate::task::{Result, TaskError};
use ai_company_domain::{
    identity::TaskId,
    task::{Participant, Task},
    EmploymentId,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
pub type Outputs = std::collections::BTreeMap<String, Value>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub expected: i32,
    pub source: Uuid,
    pub output: String,
    pub input: String,
    pub kind: String,
    pub required_at: String,
}

impl Binding {
    pub fn validate(&self) -> Result<()> {
        validate_fields(&self.input, &self.output, &self.kind, &self.required_at)
    }
}

pub(crate) fn validate_fields(
    input: &str,
    output: &str,
    kind: &str,
    required_at: &str,
) -> Result<()> {
    if input.is_empty()
        || input.len() > 100
        || !input
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        || output.trim().is_empty()
        || !matches!(kind, "integer" | "text")
        || !matches!(required_at, "execute" | "integrate")
    {
        return Err(TaskError::Invalid);
    }
    Ok(())
}
pub fn matches_kind(value: &Value, kind: &str) -> bool {
    match kind {
        "integer" => value.as_i64().is_some(),
        "text" => value.as_str().is_some_and(|s| !s.trim().is_empty()),
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDraft {
    pub name: String,
    pub content: String,
    pub audience: String,
    #[serde(default)]
    pub department_owned: bool,
    pub expected: Option<i32>,
}

impl FileDraft {
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty()
            || self.name.contains(['/', '\\'])
            || matches!(self.name.as_str(), "." | "..")
            || !matches!(self.audience.as_str(), "private" | "department" | "company")
            || (self.department_owned && self.audience == "private")
        {
            return Err(TaskError::Invalid);
        }
        Ok(())
    }
}

#[async_trait]
pub trait DeliveryStore: Send + Sync {
    async fn bind_input(&self, actor: Participant, id: TaskId, b: Binding) -> Result<Task>;
    async fn submission(
        &self,
        actor: Participant,
        id: TaskId,
        version: Option<i32>,
    ) -> Result<Value>;
    async fn task_inputs(&self, actor: EmploymentId, id: TaskId, phase: &str) -> Result<Value>;
    async fn save_file(
        &self,
        actor: EmploymentId,
        id: Option<Uuid>,
        draft: FileDraft,
    ) -> Result<Value>;
    async fn files(&self, actor: EmploymentId, id: Option<Uuid>) -> Result<Value>;
}
