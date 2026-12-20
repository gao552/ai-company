//! Trusted callers bind either the human owner or a current employment.
use crate::{
    context::{Requirement, ResolvedBrief, Source, TaskBrief},
    ports::StoreError,
};
use ai_company_domain::{
    identity::TaskId,
    task::{Action, Participant, Task, TransitionError},
    EmploymentId,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use thiserror::Error;

pub struct Proposal {
    pub parent: Option<TaskId>,
    pub candidate: EmploymentId,
    pub objective: String,
    pub criteria: String,
    pub dependencies: Vec<TaskId>,
}

#[derive(Debug)]
pub struct Event {
    pub actor: Participant,
    pub version: i32,
    pub action: String,
    pub note: String,
    pub snapshot: serde_json::Value,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Debug, Error)]
pub enum TaskError {
    #[error("record the mandatory kickoff before splitting or submitting")]
    KickoffRequired,
    #[error("inactive or unauthorized participant")]
    Forbidden,
    #[error("invalid proposal or transition")]
    Invalid,
    #[error("task missing or inaccessible")]
    NotFound,
    #[error("unfinished children or dependencies")]
    Unfinished,
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl From<TransitionError> for TaskError {
    fn from(value: TransitionError) -> Self {
        match value {
            TransitionError::KickoffRequired => Self::KickoffRequired,
            TransitionError::Forbidden => Self::Forbidden,
            TransitionError::Invalid => Self::Invalid,
            TransitionError::Unfinished => Self::Unfinished,
        }
    }
}

pub type Result<T> = std::result::Result<T, TaskError>;

#[async_trait]
pub trait TaskStore: Sync {
    async fn publish_requirement(
        &self,
        actor: Participant,
        source: Source,
        requirement: Requirement,
    ) -> Result<()>;
    async fn task_brief(&self, actor: Participant, id: TaskId) -> Result<Option<ResolvedBrief>>;
    async fn propose(
        &self,
        actor: Participant,
        key: Option<&str>,
        proposal: Proposal,
        brief: Option<TaskBrief>,
        autonomous: bool,
    ) -> Result<Task>;
    async fn change(
        &self,
        actor: Participant,
        id: TaskId,
        expected: i32,
        action: Action,
        outputs: crate::delivery::Outputs,
        verification: Option<crate::delivery::Verification>,
    ) -> Result<Task>;
    async fn tasks(&self, actor: Participant) -> Result<Vec<Task>>;
    async fn history(&self, actor: Participant, id: TaskId) -> Result<Vec<Event>>;
}

pub struct TaskService<'a> {
    store: &'a dyn TaskStore,
    actor: Participant,
}

impl<'a> TaskService<'a> {
    pub fn new(store: &'a dyn TaskStore, actor: Participant) -> Self {
        Self { store, actor }
    }

    pub async fn propose(&self, p: Proposal) -> Result<Task> {
        self.propose_with_key(None, p).await
    }
    pub async fn propose_with_key(&self, key: Option<&str>, p: Proposal) -> Result<Task> {
        self.propose_brief(key, p, None).await
    }
    pub async fn propose_brief(
        &self,
        key: Option<&str>,
        p: Proposal,
        brief: Option<TaskBrief>,
    ) -> Result<Task> {
        self.propose_delivery(key, p, brief, false).await
    }

    pub async fn propose_delivery(
        &self,
        key: Option<&str>,
        p: Proposal,
        brief: Option<TaskBrief>,
        autonomous: bool,
    ) -> Result<Task> {
        if autonomous && (p.parent.is_some() || brief.is_none()) {
            return Err(TaskError::Invalid);
        }
        if p.objective.trim().is_empty()
            || p.objective.contains('\0')
            || p.criteria.contains('\0')
            || self.actor == Participant::Employee(p.candidate)
            || (p.parent.is_none() && !p.dependencies.is_empty())
        {
            return Err(TaskError::Invalid);
        }
        if p.parent.is_none() != matches!(self.actor, Participant::Human(_)) {
            return Err(TaskError::Forbidden);
        }
        self.store
            .propose(self.actor, key, p, brief, autonomous)
            .await
    }

    pub async fn change(&self, id: TaskId, expected: i32, action: Action) -> Result<Task> {
        self.store
            .change(self.actor, id, expected, action, Default::default(), None)
            .await
    }

    pub async fn submit(
        &self,
        id: TaskId,
        expected: i32,
        summary: String,
        outputs: crate::delivery::Outputs,
    ) -> Result<Task> {
        self.submit_checked(id, expected, summary, outputs, None)
            .await
    }
    pub async fn submit_checked(
        &self,
        id: TaskId,
        expected: i32,
        summary: String,
        outputs: crate::delivery::Outputs,
        verification: Option<crate::delivery::Verification>,
    ) -> Result<Task> {
        self.store
            .change(
                self.actor,
                id,
                expected,
                Action::Submit(summary),
                outputs,
                verification,
            )
            .await
    }
    pub async fn tasks(&self) -> Result<Vec<Task>> {
        self.store.tasks(self.actor).await
    }
    pub async fn history(&self, id: TaskId) -> Result<Vec<Event>> {
        self.store.history(self.actor, id).await
    }
}
