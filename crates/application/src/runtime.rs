//! Execution inputs come from the accepted task, never from a meeting transcript.
use crate::ports::StoreResult;
use ai_company_domain::identity::TaskId;
use ai_company_domain::{AgentId, EmploymentId};
use async_trait::async_trait;
use std::collections::{HashSet, VecDeque};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum Work<'a> {
    Meeting { topic: &'a str, interface: &'a str },
    Plan(TaskId),
    Execute(TaskId),
    Review(TaskId),
    Integrate(TaskId),
}

impl Work<'_> {
    pub fn scope(self) -> (&'static str, Option<TaskId>) {
        match self {
            Self::Meeting { .. } => ("meeting", None),
            Self::Plan(id) => ("plan", Some(id)),
            Self::Execute(id) => ("execute", Some(id)),
            Self::Review(id) => ("review", Some(id)),
            Self::Integrate(id) => ("integrate", Some(id)),
        }
    }
}

pub struct Job {
    pub id: Uuid,
    pub employment: EmploymentId,
    pub name: String,
    pub position: String,
    pub prompt: String,
    pub progress: String,
    pub purpose: String,
    pub steps: i64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Continue,
    Wait,
    Done,
    Failed,
}

pub struct Step {
    pub outcome: Outcome,
    pub progress: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

pub struct RunStatus {
    pub state: String,
    pub progress: String,
    pub steps: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

#[async_trait]
pub trait RuntimeStore: Sync {
    async fn enqueue(&self, actor: EmploymentId, work: Work<'_>) -> StoreResult<Uuid>;
    async fn resume(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()>;
    async fn status(&self, actor: EmploymentId, id: Uuid) -> StoreResult<Option<RunStatus>>;
    async fn ready_agents(&self) -> StoreResult<Vec<AgentId>>;
    async fn next_job(&self, agent: AgentId) -> StoreResult<Option<Job>>;
    async fn checkpoint(&self, job: &Job, step: &Step) -> StoreResult<()>;
}

/// One queue entry per employee, including employees currently holding a slot.
#[derive(Default)]
pub struct Rotation {
    ready: VecDeque<AgentId>,
    present: HashSet<AgentId>,
}

impl Rotation {
    pub fn offer(&mut self, agent: AgentId) {
        if self.present.insert(agent) {
            self.ready.push_back(agent);
        }
    }
    pub fn dispatch(&mut self) -> Option<AgentId> {
        self.ready.pop_front()
    }
    pub fn release(&mut self, agent: AgentId) {
        self.present.remove(&agent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn employees_share_slots_not_jobs() {
        let mut q = Rotation::default();
        let people: Vec<_> = (0..10).map(|_| AgentId::generate()).collect();
        for &p in &people {
            q.offer(p);
            q.offer(p);
        }
        for &p in &people {
            assert_eq!(q.dispatch(), Some(p));
            q.offer(p);
            q.release(p);
            q.offer(p);
        }
        for &p in &people {
            assert_eq!(q.dispatch(), Some(p));
            q.release(p);
        }
        assert_eq!(q.dispatch(), None);
    }
}
