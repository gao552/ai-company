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
    #[serde(default)]
    pub forward_inputs: Vec<ForwardInput>,
    pub objective: String,
    #[serde(default)]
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

/// A parent input is selected by its local name. Its source, type and
/// accepted version come from the task, never from the planner's reply.
#[derive(serde::Deserialize, serde::Serialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct ForwardInput {
    pub name: String,
    pub required_at: String,
}

impl ForwardInput {
    pub fn valid(&self) -> bool {
        !self.name.is_empty()
            && self.name.len() <= 100
            && self
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
            && matches!(
                self.required_at.as_str(),
                "execute" | "delivery" | "reference"
            )
    }

    pub fn valid_list(inputs: &[Self]) -> bool {
        let mut seen = HashSet::new();
        inputs.iter().all(|i| i.valid() && seen.insert(&i.name))
    }

    pub fn offered(&self, handoff: &serde_json::Value) -> bool {
        handoff["inputs"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["name"].as_str() == Some(self.name.as_str()))
        })
    }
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
    const HANDOFF_FIELDS: [&'static str; 3] = ["bindings", "depends_on", "forward_inputs"];

    /// Repair misplaced package fields before review and persistence. Leave
    /// conflicting values intact so strict validation rejects the proposal.
    pub fn normalize_handoffs(value: &mut serde_json::Value) {
        let Some(packages) = value.get_mut("packages").and_then(|v| v.as_array_mut()) else {
            return;
        };
        for package in packages {
            for field in Self::HANDOFF_FIELDS {
                if package
                    .get(field)
                    .is_some_and(|top| Some(top) != package["brief"].get(field))
                {
                    continue;
                }
                if let Some(item) = package
                    .get_mut("brief")
                    .and_then(|v| v.as_object_mut())
                    .and_then(|brief| brief.remove(field))
                {
                    package[field] = item;
                }
            }
        }
    }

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
        // One package with its own handoff is still a scoped assignment.
        // Never overwrite the chosen scope or mask an unauthorized reference.
        if !package.is_object() || package.get("brief").is_some() {
            return;
        }
        let b = &context["brief"];
        let Some(inputs) = b["inputs"].as_array() else {
            return;
        };
        let refs: Vec<_> = inputs.iter().map(|f| &f["key"]).collect();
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
    ) -> Result<Self, String> {
        let plan: Self = serde_path_to_error::deserialize(value).map_err(|error| {
            let path = error.path().to_string();
            let detail = error.inner().to_string();
            let hint = if detail.starts_with("missing field") || detail.starts_with("checks[") {
                detail
            } else if let Some((package, field)) = path
                .rsplit_once(".brief.")
                .filter(|(_, field)| Self::HANDOFF_FIELDS.contains(field))
            {
                format!("请核对交接内容，只在 {package}.{field} 保留一份，与 brief 同级。")
            } else if path.contains(".owner") {
                "请指定一个获授权的 report 或 vacancy。".into()
            } else {
                "请核对该字段的交接格式。".into()
            };
            format!("{path} {hint}")
        })?;
        if plan.follow_up.as_ref().is_some_and(|f| !f.valid(true)) {
            return Err("follow_up 需要标题和有效的延时或事件。".into());
        }
        if plan.packages.is_empty() {
            return Err("packages 没有可派发的任务。".into());
        }
        let mut vacancies = std::collections::HashMap::new();
        let mut kinds = std::collections::HashMap::new();
        for (index, work) in plan.packages.iter().enumerate() {
            let at = |field: &str, reason: &str| format!("packages[{index}].{field} {reason}");
            let mut seen = HashSet::new();
            if work
                .depends_on
                .iter()
                .any(|&n| n >= index || !seen.insert(n))
            {
                return Err(at(
                    "depends_on",
                    "只能引用前面工作包的索引，从 0 开始且不可重复。",
                ));
            }
            let mut inputs = HashSet::new();
            for b in &work.bindings {
                crate::delivery::validate_fields(&b.input, &b.output, &b.kind, &b.required_at)
                    .map_err(|_| at("bindings", "请核对字段名、类型和阶段。"))?;
                if work.brief.is_none()
                    || b.source >= index
                    || !plan.packages[b.source]
                        .brief
                        .as_ref()
                        .is_some_and(|s| s.outputs.contains(&b.output))
                {
                    return Err(at(
                        "bindings",
                        "绑定须有 brief，且 source 只能引用前面工作包已声明的输出。",
                    ));
                }
                if !inputs.insert(&b.input)
                    || kinds
                        .insert((b.source, &b.output), &b.kind)
                        .is_some_and(|k| k != &b.kind)
                {
                    return Err(at(
                        "bindings",
                        "同一工作包的输入名不能重复，同一输出的绑定类型必须一致。",
                    ));
                }
            }
            if !ForwardInput::valid_list(&work.forward_inputs)
                || work.forward_inputs.iter().any(|i| inputs.contains(&i.name))
            {
                return Err(at("forward_inputs",
                    "按上级输入名转交，required_at 可选 execute、delivery、reference。同一工作包内不可重名或与 bindings 冲突。"));
            }
            if work.objective.trim().is_empty() || work.objective.contains('\0') {
                return Err(at("objective", "请说明工作目标。"));
            }
            if work.criteria.contains('\0') {
                return Err(at("criteria", "不能含空字符。"));
            }
            match &work.owner{
                Target::Report(id) if *id==manager.into_uuid() || !reports.contains(id)=>
                    return Err(at("owner.report", "只能填写当前可派名单 direct_reports 中的任职 ID，不能分给自己或直接使用通讯录。可邀请时先请合适的同部门同事入组，确实缺人再填写 vacancy。")),
                Target::Vacancy(role) => {
                    if role.title().is_empty() || role.title().contains('\0')
                       || matches!(role, Vacancy::Defined(def) if !def.valid()) {
                        return Err(at("owner.vacancy", "请核对待招岗位信息。"));
                    }
                    if vacancies.insert(role.title(),role).is_some_and(|prev|prev!=role) {
                        return Err(at("owner.vacancy", "同名空缺的岗位说明须一致。"));
                    }
                }
                _=>{}
            }
        }
        Ok(plan)
    }

    /// This is prompt feedback only. The store rechecks current authorization
    /// when applying the plan. Unused inputs never hold up delegation.
    pub fn validate_forward_inputs(&self, handoff: &serde_json::Value) -> Result<(), String> {
        for (index, package) in self.packages.iter().enumerate() {
            if let Some(i) = package
                .forward_inputs
                .iter()
                .position(|v| !v.offered(handoff))
            {
                return Err(format!("packages[{index}].forward_inputs[{i}].name 只能引用 handoff.inputs 中已有的名称。"));
            }
        }
        Ok(())
    }

    pub fn resolve_briefs(
        &self,
        parent: Option<&ResolvedBrief>,
    ) -> Result<Vec<Option<ResolvedBrief>>, String> {
        // A manager may retain inputs for integration or ask several people
        // to do the same work independently. Validate each handoff in isolation.
        let mut result = Vec::new();
        for (index, package) in self.packages.iter().enumerate() {
            let at = |reason: &str| format!("packages[{index}].brief {reason}");
            let brief = child_brief(parent, package.brief.as_ref()).map_err(at)?;
            if let (Some(b), Some(parent)) = (&brief, parent) {
                b.validate_scope(&package.objective, &package.criteria, &parent.inputs)
                    .map_err(at)?;
            }
            result.push(brief);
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

#[derive(Clone)]
pub struct Job {
    pub images: Vec<crate::material::Preview>,
    /// Employee-only context, including any personal notes. Never a source of permissions.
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

impl Job {
    pub fn is_kickoff(&self) -> bool {
        self.purpose == "kickoff"
            || self.purpose == "meeting"
                && serde_json::from_str::<serde_json::Value>(&self.prompt)
                    .is_ok_and(|data| data["opening"].is_string())
    }

    /// Only proposals that can leave the speaker/planner need a fresh review.
    pub fn needs_publication_review(&self, outcome: Outcome, progress: &str) -> bool {
        match outcome {
            Outcome::Done | Outcome::FollowUp | Outcome::Wait => {
                self.is_kickoff() || self.purpose == "plan"
            }
            Outcome::Coordinate => {
                let action =
                    serde_json::from_str::<serde_json::Value>(progress).unwrap_or_default();
                match action["action"].as_str() {
                    Some("request_hire" | "append_task") => true,
                    Some(
                        "message" | "meet" | "request_support" | "request_input" | "report_issue",
                    ) => self.is_kickoff() || self.purpose == "plan",
                    _ => false,
                }
            }
            _ => false,
        }
    }

    pub fn study(&self) -> Option<&serde_json::Value> {
        self.coordination.as_ref()?.get("study")
    }

    pub fn is_knowledge(&self) -> bool {
        self.coordination
            .as_ref()
            .is_some_and(|c| c["knowledge"].is_object())
    }

    /// The directory is for contacting people, including those who cannot be assigned
    /// work. Page it independently so it cannot reintroduce the full staff list.
    pub fn attach_team(&mut self, team: serde_json::Value) {
        use serde_json::{json, Value};
        const PAGE: usize = 6;
        let Some(data) = &mut self.coordination else {
            return;
        };
        let query = team["query"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let offset = team["offset"].as_u64().unwrap_or_default() as usize;
        if let Some(people) = data["colleagues"].as_array_mut() {
            let mut matches = people.iter().filter(|person| {
                if team["employee"].is_string() {
                    return person["id"] == team["employee"];
                }
                query.is_empty()
                    || ["name", "position", "department"].iter().any(|key| {
                        person[*key]
                            .as_str()
                            .is_some_and(|s| s.to_lowercase().contains(&query))
                    })
            });
            let page: Vec<_> = matches.by_ref().skip(offset).take(PAGE).cloned().collect();
            let more = matches.next().is_some();
            *people = page;
            data["directory"] = json!({"offset":offset, "has_more":more});
        }
        if data["project"]["members"]
            .as_array()
            .is_some_and(|v| v.len() > PAGE)
        {
            let mut visible = vec![json!(self.employment.into_uuid())];
            for list in [&data["colleagues"], &team["members"]] {
                visible.extend(
                    list.as_array()
                        .into_iter()
                        .flatten()
                        .map(|person| person["id"].clone()),
                );
            }
            if let Some(ids) = data["project"]["members"].as_array_mut() {
                let count = ids.len();
                ids.retain(|id| visible.contains(id));
                data["project"]["member_count"] = Value::from(count);
            }
        }
        data["team"] = team;
    }

    /// Keep the complete roster for validating a plan assembled across pages.
    /// Only the current page travels with a model prompt or employee API response.
    pub fn assignment_for_employee(&self) -> std::borrow::Cow<'_, str> {
        let Some(page) = self
            .coordination
            .as_ref()
            .and_then(|c| c["team"]["members"].as_array())
        else {
            return self.prompt.as_str().into();
        };
        let Ok(mut assignment) = serde_json::from_str::<serde_json::Value>(&self.prompt) else {
            return self.prompt.as_str().into();
        };
        if let Some(reports) = assignment["direct_reports"].as_array_mut() {
            reports.retain(|r| page.iter().any(|person| person["id"] == r["id"]));
            return assignment.to_string().into();
        }
        self.prompt.as_str().into()
    }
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
pub trait RuntimeStore: Sync + crate::inspection::InspectionStore {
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
    fn parallel_and_partial_assignments_preserve_the_authors_notes() {
        use serde_json::json;
        let manager = EmploymentId::generate();
        let reports = [Uuid::new_v4(), Uuid::new_v4()];
        let parent: ResolvedBrief = serde_json::from_value(json!({
            "source":{"id":Uuid::new_v4(),"version":1},
            "inputs":[{"key":"a","text":"原始记录"},{"key":"b","text":"上级留用"}],
            "outputs":["定稿"],"checks":[]
        }))
        .unwrap();
        let packages:Vec<_>=(0..13).map(|index|json!({
            "owner":{"report":reports[index%2]},"objective":"独立核对相同材料",
            "brief":{"refs":["a"],"outputs":["核对结果"],"checks":["说明背景","写下依据","说明差异","记录限制"]}
        })).collect();
        let validate =
            |packages| Delegation::validate(json!({"packages":packages}), manager, &reports);
        let plan = validate(json!(packages)).unwrap();
        let resolved = plan.resolve_briefs(Some(&parent)).unwrap();
        assert_eq!(
            resolved
                .iter()
                .flatten()
                .map(|b| b.checks.len())
                .sum::<usize>(),
            52
        );
        for b in resolved.iter().flatten() {
            assert_eq!(b.inputs, parent.inputs[..1]);
            assert_eq!(b.checks[3].text, "记录限制");
        }
        let mut custom = json!({"packages":[packages[0]]});
        let context = json!({"brief":parent,"delivery_keys":["定稿"],"objective":"总目标","criteria":"最终要求"});
        Delegation::inherit_whole(&mut custom, &context);
        assert_eq!(custom["packages"][0], packages[0]);
        custom["packages"][0]["brief"]["refs"] = json!(["outside"]);
        Delegation::inherit_whole(&mut custom, &context);
        let error = validate(custom["packages"].clone())
            .unwrap()
            .resolve_briefs(Some(&parent))
            .unwrap_err();
        assert!(error.contains("packages[0].brief"));
        let mut invalid = packages;
        invalid[4]["brief"]["checks"] = json!(["有效",{"wrong":"缺少说明"}]);
        let error = validate(json!(invalid)).unwrap_err();
        assert!(
            error.contains("packages[4].brief.checks") && !error.contains("report"),
            "{error}"
        );
    }

    #[test]
    fn misplaced_handoffs_preserve_values_and_cannot_override_package_fields() {
        use serde_json::json;
        let manager = EmploymentId::generate();
        let report = Uuid::new_v4();
        let mut draft = json!({"packages":[
            {"owner":{"report":report},"objective":"核查","brief":{"outputs":["record"]}},
            {"owner":{"report":report},"objective":"汇编","depends_on":[0],"brief":{
                "outputs":["summary"],"depends_on":[0],
                "bindings":[{"source":0,"output":"record","input":"entry","kind":"text","required_at":"execute"}],
                "forward_inputs":[{"name":"appendix","required_at":"reference"}]
            }}
        ]});
        let original = draft["packages"][1]["brief"].clone();
        Delegation::normalize_handoffs(&mut draft);
        let package = &draft["packages"][1];
        assert_eq!(package["brief"], json!({"outputs":["summary"]}));
        for field in Delegation::HANDOFF_FIELDS {
            assert_eq!(package[field], original[field]);
        }
        assert!(Delegation::validate(draft.clone(), manager, &[report]).is_ok());
        assert!(Delegation::validate(draft.clone(), manager, &[]).is_err());

        draft["packages"][1]["brief"]["bindings"] = json!([]);
        let conflict = draft.clone();
        Delegation::normalize_handoffs(&mut draft);
        assert_eq!(draft, conflict);
        let error = Delegation::validate(draft, manager, &[report]).unwrap_err();
        assert!(
            error.contains("packages[1].brief.bindings") && error.contains("packages[1].bindings")
        );
    }

    #[test]
    fn forwarding_is_selective_and_cannot_replace_a_sibling_input() {
        use serde_json::json;
        let manager = EmploymentId::generate();
        let report = Uuid::new_v4();
        let handoff =
            json!({"inputs":[{"name":"picture","ready":false},{"name":"timeline","ready":true}]});
        let mut work = json!({
            "owner":{"report":report},"objective":"混音","brief":{"outputs":["mix"]}
        });
        let validate = |item: &serde_json::Value| {
            Delegation::validate(json!({"packages":[item]}), manager, &[report])?
                .validate_forward_inputs(&handoff)
        };
        assert!(validate(&work).is_ok());
        for phase in ["reference", "execute", "delivery"] {
            work["forward_inputs"] = json!([{"name":"picture","required_at":phase}]);
            assert!(validate(&work).is_ok());
        }
        for invalid in [
            json!([{"name":"outside","required_at":"delivery"}]),
            json!([{"name":"picture","required_at":"integrate"}]),
            json!([{"name":"picture","required_at":"execute","source":0}]),
            json!([{"name":"picture","required_at":"execute"},{"name":"picture","required_at":"reference"}]),
        ] {
            work["forward_inputs"] = invalid;
            assert!(validate(&work).unwrap_err().contains("forward_inputs"));
        }
        work["forward_inputs"] = json!([{"name":"picture","required_at":"delivery"}]);
        let mut second = work.clone();
        second["bindings"] = json!([
            {"input":"picture","source":0,"output":"mix","kind":"text","required_at":"execute"}
        ]);
        let both = |other: &serde_json::Value| {
            Delegation::validate(json!({"packages":[work,other]}), manager, &[report])
        };
        assert!(both(&second)
            .unwrap_err()
            .contains("packages[1].forward_inputs"));
        second["bindings"][0]["input"] = json!("other");
        assert!(both(&second)
            .unwrap()
            .validate_forward_inputs(&handoff)
            .is_ok());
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
