//! Execution inputs come from the accepted task, never from a meeting transcript.
use crate::{
    context::{child_brief, ResolvedBrief, TaskBrief},
    ports::StoreResult,
};
use ai_company_domain::identity::TaskId;
use ai_company_domain::{AgentId, EmploymentId};
use async_trait::async_trait;
use std::collections::{HashSet, VecDeque};
use uuid::Uuid;

#[derive(serde::Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    pub follow_up: Option<crate::agenda::FollowUp>,
    pub packages: Vec<Package>,
}

#[derive(serde::Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub owner: Target,
    #[serde(default)]
    pub depends_on: Vec<usize>,
    #[serde(default)]
    pub bindings: Vec<PackageBinding>,
    pub objective: String,
    pub criteria: String,
    #[serde(default)]
    pub brief: Option<TaskBrief>,
}

#[derive(serde::Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct PackageBinding {
    pub source: usize,
    pub output: String,
    pub input: String,
    pub kind: String,
    pub required_at: String,
}

#[derive(serde::Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Report(Uuid),
    Vacancy(Vacancy),
}

#[derive(serde::Deserialize, Debug, PartialEq)]
#[serde(untagged)]
pub enum Vacancy {
    Title(String),
    Defined(crate::employee::RoleDefinition),
}

impl Vacancy {
    pub fn title(&self) -> &str {
        match self {
            Self::Title(title) => title,
            Self::Defined(role) => &role.role_title,
        }
        .trim()
    }
}

impl Delegation {
    // Assignment of a whole job delegates authority, not authorship of the brief.
    pub fn inherit_whole(value: &mut serde_json::Value, context: &serde_json::Value) {
        if !context["delivery_keys"].is_array() {
            return;
        }
        let Some([package]) = value
            .get_mut("packages")
            .and_then(|v| v.as_array_mut())
            .map(Vec::as_mut_slice)
        else {
            return;
        };
        if !package.is_object() {
            return;
        }
        let b = &context["brief"];
        let refs: Vec<_> = b["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| &f["key"])
            .collect();
        package["objective"] = context["objective"].clone();
        package["criteria"] = context["criteria"].clone();
        let mut child =
            serde_json::json!({"refs":refs,"outputs":b["outputs"],"checks":b["checks"]});
        if let Some(spec_refs) = b.get("spec_refs").filter(|v| v.is_array()) {
            child["spec_refs"] = spec_refs.clone();
        }
        package["brief"] = child;
    }

    pub fn validate(
        value: serde_json::Value,
        manager: EmploymentId,
        reports: &[Uuid],
    ) -> Result<Self, &'static str> {
        let plan: Self = serde_json::from_value(value)
            .map_err(|_| "请只返回约定的 packages 对象，每项明确指定一个 report 或 vacancy。")?;
        if plan.follow_up.as_ref().is_some_and(|f| !f.valid(true)) {
            return Err("个人计划须提供标题和有效的延时或事件。");
        }
        if plan.packages.is_empty() {
            return Err("必须提出至少一个可独立交付的工作包。");
        }
        let mut vacancies = std::collections::HashMap::new();
        let mut kinds = std::collections::HashMap::new();
        for (index, work) in plan.packages.iter().enumerate() {
            let mut seen = HashSet::new();
            if work
                .depends_on
                .iter()
                .any(|&n| n >= index || !seen.insert(n))
            {
                return Err("depends_on 只能引用前面工作包的索引，从 0 开始且不可重复。");
            }
            let mut inputs = HashSet::new();
            for b in &work.bindings {
                crate::delivery::validate_fields(&b.input, &b.output, &b.kind, &b.required_at)
                    .map_err(|_| "bindings 的字段名、类型或阶段无效。")?;
                if work.brief.is_none()
                    || b.source >= index
                    || !plan.packages[b.source]
                        .brief
                        .as_ref()
                        .is_some_and(|s| s.outputs.contains(&b.output))
                {
                    return Err("绑定须有 brief，且 source 只能引用前面工作包已声明的输出。");
                }
                if !inputs.insert(&b.input)
                    || kinds
                        .insert((b.source, &b.output), &b.kind)
                        .is_some_and(|k| k != &b.kind)
                {
                    return Err("同一工作包的输入名不能重复，同一输出的绑定类型必须一致。");
                }
            }
            if work.objective.trim().is_empty() || work.criteria.trim().is_empty() {
                return Err("每项须提供独立目标与验收条件。");
            }
            match &work.owner{
                Target::Report(id) if *id==manager.into_uuid() || !reports.contains(id)=>
                    return Err("只能委派 direct_reports 中的任职 ID，不能分给自己。无人可用时填写 vacancy。"),
                Target::Vacancy(role) => {
                    if role.title().is_empty() || role.title().contains('\0')
                       || matches!(role, Vacancy::Defined(def) if !def.valid()) {
                        return Err("请完整说明待招岗位、职责、能力要求和原因。");
                    }
                    if vacancies.insert(role.title(),role).is_some_and(|prev|prev!=role) {
                        return Err("同名空缺的岗位说明须一致。");
                    }
                }
                _=>{}
            }
        }
        Ok(plan)
    }

    pub fn resolve_briefs(
        &self,
        parent: Option<&ResolvedBrief>,
    ) -> Result<Vec<Option<ResolvedBrief>>, &'static str> {
        let mut covered = HashSet::new();
        let mut packages = HashSet::new();
        let mut result = Vec::new();
        for package in &self.packages {
            let brief = child_brief(parent, package.brief.as_ref())?;
            if let Some(b) = &brief {
                b.validate_scope(
                    &package.objective,
                    &package.criteria,
                    &parent.ok_or("缺少上级任务说明")?.inputs,
                )?;
                let keys: Vec<_> = b.inputs.iter().map(|f| f.key.clone()).collect();
                covered.extend(keys.iter().cloned());
                if !packages.insert((package.objective.trim(), keys, b.outputs.clone())) {
                    return Err("不能重复分派相同工作包。");
                }
            }
            result.push(brief);
        }
        if parent.is_some_and(|b| b.inputs.iter().any(|f| !covered.contains(&f.key))) {
            return Err("分工遗漏了当前任务的需求片段。");
        }
        Ok(result)
    }

    pub fn vacancies(&self) -> bool {
        self.packages
            .iter()
            .any(|p| matches!(p.owner, Target::Vacancy(_)))
    }
}

#[derive(Clone, Copy)]
pub enum Work<'a> {
    Meeting {
        topic: &'a str,
        interface: &'a str,
    },
    Opening {
        summarize: bool,
        prior_jobs: &'a [Uuid],
        materials: &'a [Uuid],
        source: Uuid,
        topic: &'a str,
        discussion: &'a str,
    },
    Kickoff(TaskId),
    Plan(TaskId),
    Execute(TaskId),
    Review(TaskId),
    Unblock(TaskId),
    Integrate(TaskId),
    Reflect(TaskId),
}

impl Work<'_> {
    pub fn scope(self) -> (&'static str, Option<TaskId>) {
        match self {
            Self::Meeting { .. } | Self::Opening { .. } => ("meeting", None),
            Self::Kickoff(id) => ("kickoff", Some(id)),
            Self::Plan(id) => ("plan", Some(id)),
            Self::Execute(id) => ("execute", Some(id)),
            Self::Unblock(id) => ("unblock", Some(id)),
            Self::Review(id) => ("review", Some(id)),
            Self::Reflect(id) => ("reflect", Some(id)),
            Self::Integrate(id) => ("integrate", Some(id)),
        }
    }
}

pub struct Job {
    pub images: Vec<crate::material::Preview>,
    /// Public directory and project-scoped decisions. Never a source of file permissions.
    pub coordination: Option<serde_json::Value>,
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
    FollowUp,
    Coordinate,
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
    async fn assistance_requests(
        &self,
        owner: ai_company_domain::HumanId,
    ) -> crate::employee::Result<serde_json::Value>;
    async fn answer_assistance(
        &self,
        owner: ai_company_domain::HumanId,
        job: Uuid,
        step: i64,
        completed: bool,
    ) -> crate::employee::Result<()>;
    async fn enqueue(&self, actor: EmploymentId, work: Work<'_>) -> StoreResult<Uuid>;
    async fn resume(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()>;
    async fn resume_execution(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()>;
    async fn status(&self, actor: EmploymentId, id: Uuid) -> StoreResult<Option<RunStatus>>;
    async fn ready_agents(&self) -> StoreResult<Vec<AgentId>>;
    async fn next_job(&self, agent: AgentId) -> StoreResult<Option<Job>>;
    async fn checkpoint(&self, job: &Job, step: &Step) -> StoreResult<()> {
        self.checkpoint_session(job, step, None).await
    }
    async fn checkpoint_session(
        &self,
        job: &Job,
        step: &Step,
        session: Option<&[u8]>,
    ) -> StoreResult<()>;
    async fn tool_session(&self, job: &Job) -> StoreResult<Option<Vec<u8>>>;
    async fn check_execution(&self, job: &Job) -> StoreResult<()>;
    async fn pause(&self, actor: EmploymentId, id: Uuid) -> StoreResult<()>;
    async fn work_files(&self, actor: EmploymentId, task: TaskId)
        -> StoreResult<serde_json::Value>;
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
    fn plans_only_delegate_to_reports_or_vacancies() {
        use serde_json::json;
        let manager = EmploymentId::generate();
        let report = Uuid::new_v4();
        let check = |owner| {
            Delegation::validate(
                json!({"packages":[{
                    "owner":owner,"objective":"求解并自检","criteria":"提供可验证的证明"
                }]}),
                manager,
                &[report],
            )
        };
        assert!(check(json!({"report":manager.into_uuid()})).is_err());
        assert!(check(json!({"report":Uuid::new_v4()})).is_err());
        assert!(check(json!({"report":report,"vacancy":"工程师"})).is_err());
        assert!(check(json!({"report": "我自己"})).is_err());
        assert!(!check(json!({"report":report})).unwrap().vacancies());
        assert!(check(json!({"vacancy":"算法工程师"})).unwrap().vacancies());
    }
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
