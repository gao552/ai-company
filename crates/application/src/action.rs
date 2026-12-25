//! Employee commands are shared by the HTTP work queue and model adapters.
//! The caller supplies only a decision. The authenticated job determines scope.
use crate::runtime::{ForwardInput, Job, Outcome};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

/// Preparation is personal work. Only a delay request's reason is public.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Preparation {
    Continue { progress: String },
    Pause { progress: String },
    RequestDelay { progress: String, reason: String },
    Recall { progress: String, query: String },
    ReadMaterial { progress: String, material: Uuid },
    Revisit { progress: String, step: i64 },
    Research { progress: String, request: Value },
    Done { progress: String },
}

impl Preparation {
    pub fn parse(raw: &str) -> Option<Self> {
        let command: Self = serde_json::from_str(raw).ok()?;
        let valid =
            |s: &str, max| !s.trim().is_empty() && !s.contains('\0') && s.chars().count() <= max;
        let ok = match &command {
            Self::RequestDelay { reason, .. } => valid(reason, 500),
            Self::Recall { query, .. } => valid(query, 200),
            Self::Revisit { step, .. } => *step > 0,
            Self::Research { request, .. } => request.is_object(),
            _ => true,
        };
        (ok && valid(command.note(), 8000)).then_some(command)
    }
    pub fn note(&self) -> &str {
        match self {
            Self::Continue { progress }
            | Self::Pause { progress }
            | Self::RequestDelay { progress, .. }
            | Self::Recall { progress, .. }
            | Self::ReadMaterial { progress, .. }
            | Self::Revisit { progress, .. }
            | Self::Research { progress, .. }
            | Self::Done { progress } => progress,
        }
    }
}

pub fn is_preparation(job: &Job) -> bool {
    job.purpose == "agenda" && assignment(job)["source"] == "research"
}

/// A project lead can revisit an issued requirement, never an arbitrary document.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalSource {
    Opening,
    Original,
    Current,
    Revision(i32),
}

/// Only the topic travels with the invitation. Progress stays with the caller.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Coordination {
    ShowProgress {
        outputs: crate::delivery::Outputs,
        progress: String,
    },
    RequestInspection {
        outputs: crate::delivery::Outputs,
        question: Option<String>,
        progress: String,
    },
    ListInspections {
        offset: u32,
        progress: String,
    },
    InspectWork {
        task_id: Uuid,
        snapshot: Option<Uuid>,
        progress: String,
    },
    InspectionFeedback {
        snapshot: Uuid,
        feedback: String,
        progress: String,
    },
    RequestInput {
        request: String,
        progress: String,
    },
    RequestInputReview {
        source: Uuid,
        submission: i32,
        output: String,
        question: String,
        progress: String,
    },
    ForwardInputs {
        task_id: Uuid,
        inputs: Vec<ForwardInput>,
        progress: String,
    },
    UpdateIntroduction {
        introduction: String,
        expected: i32,
        progress: String,
    },
    RecallTeam {
        #[serde(default)]
        query: String,
        employee: Option<Uuid>,
        #[serde(default)]
        offset: u32,
        progress: String,
    },
    RememberColleague {
        employee: Uuid,
        expected: i32,
        note: String,
        progress: String,
    },
    RequestHire {
        role: crate::employee::RoleDefinition,
    },
    InviteProject {
        employee: Uuid,
        support_minutes: Option<u32>,
        progress: String,
    },
    AcceptProject,
    DeclineProject,
    ReadMaterial {
        material: Uuid,
        progress: String,
    },
    ReadProjectGoal {
        source: GoalSource,
        progress: String,
    },
    RequestSupport {
        recipients: Vec<Uuid>,
        topic: String,
        minutes: u32,
        #[serde(default)]
        materials: Vec<Uuid>,
        progress: String,
    },
    CheckSupport,
    DeclineSupport,
    RequestHelp {
        request: String,
        progress: String,
    },
    RequestAccess {
        kind: String,
        request: String,
        progress: String,
    },
    CancelPlan {
        plan_id: Uuid,
        progress: String,
    },
    Schedule {
        plan: crate::agenda::FollowUp,
        progress: String,
    },
    Message {
        recipient: Uuid,
        body: String,
        progress: String,
    },
    Meet {
        topic: String,
        invitees: Vec<Uuid>,
        progress: String,
        #[serde(default)]
        after_minutes: u16,
        #[serde(default)]
        materials: Vec<Uuid>,
    },
    AppendTask {
        work: Box<crate::project::ExtraWork>,
        progress: String,
    },
    ReportIssue {
        description: String,
        progress: String,
    },
    Iterate {
        #[serde(default)]
        affected: Vec<Uuid>,
        task_id: Uuid,
        progress: String,
    },
}

pub fn valid_team_query(query: &str) -> bool {
    !query.contains('\0') && query.trim().chars().count() <= 120
}

pub fn valid_colleague_note(expected: i32, note: &str) -> bool {
    (0..i32::MAX).contains(&expected) && !note.contains('\0') && note.trim().chars().count() <= 480
}

fn team_purpose(purpose: &str) -> bool {
    matches!(purpose, "plan" | "review" | "integrate" | "unblock")
}

const OPEN_STUDY: &str = "open_study";
const STUDY: &str = "study";
const FINISH_STUDY: &str = "finish_study";
const OPEN_KNOWLEDGE: &str = "open_knowledge";
const KNOWLEDGE: &str = "knowledge";
const FINISH_KNOWLEDGE: &str = "finish_knowledge";
const UPDATE_INTRODUCTION: &str = "update_introduction";
const RECALL_TEAM: &str = "recall_team";
const REMEMBER_COLLEAGUE: &str = "remember_colleague";
const REQUEST_INPUT: &str = "request_input";
const REQUEST_INPUT_REVIEW: &str = "request_input_review";

const FORWARD_INPUTS: &str = "forward_inputs";
const SHOW_PROGRESS: &str = "show_progress";
const REQUEST_INSPECTION: &str = "request_inspection";
const INSPECT_WORK: &str = "inspect_work";
const LIST_INSPECTIONS: &str = "list_inspections";
const INSPECTION_FEEDBACK: &str = "inspection_feedback";
pub const STANDALONE_ACTIONS: &[&str] = &[
    OPEN_KNOWLEDGE,
    KNOWLEDGE,
    FINISH_KNOWLEDGE,
    UPDATE_INTRODUCTION,
    RECALL_TEAM,
    REMEMBER_COLLEAGUE,
    REQUEST_INPUT,
    REQUEST_INPUT_REVIEW,
    FORWARD_INPUTS,
    SHOW_PROGRESS,
    REQUEST_INSPECTION,
    INSPECT_WORK,
    LIST_INSPECTIONS,
    INSPECTION_FEEDBACK,
];

/// Identify the same field and accepted revision in a support receipt.
pub fn input_review_subject(item: &Value) -> String {
    format!(
        "复核任务 {} 的提交版本 {}，字段 {}。",
        item["source"], item["submission"], item["output"]
    )
}

// Local file selectors are valid only before capture. They are never stored
// as a substitute for the actual, immutable contents of the snapshot.
fn valid_preview(outputs: &crate::delivery::Outputs) -> bool {
    !outputs.is_empty()
        && outputs.values().all(|v| {
            if v.get("workspace").is_some() || v.get("file").is_some() {
                return v.as_object().is_some_and(|obj| obj.len() == 1)
                    && (v["workspace"]
                        .as_str()
                        .is_some_and(crate::delivery::valid_rel_path)
                        || v["file"]
                            .as_str()
                            .is_some_and(crate::delivery::valid_rel_path));
            }
            crate::delivery::is_valid_output_value(v)
        })
}

fn inspection_scope(job: &Job) -> Option<&Value> {
    let inspection = job.coordination.as_ref()?.get("inspection")?;
    match job.purpose.as_str() {
        "agenda"
            if matches!(
                assignment(job)["source"].as_str(),
                Some("research" | "support" | "project_invitation" | "consultation")
            ) =>
        {
            None
        }
        "execute" | "integrate" | "agenda" | "plan" | "review" | "unblock" => Some(inspection),
        _ => None,
    }
}

fn can_share(job: &Job, inspection: &Value) -> bool {
    matches!(job.purpose.as_str(), "execute" | "integrate")
        && inspection["can_share"] == true
        && assignment(job)["delivery_keys"]
            .as_array()
            .is_some_and(|keys| !keys.is_empty())
}

fn can_inspect(inspection: &Value) -> bool {
    inspection["children"]
        .as_array()
        .is_some_and(|v| !v.is_empty())
}

fn request_purpose(purpose: &str) -> bool {
    matches!(purpose, "plan" | "execute" | "integrate" | "agenda")
}

fn review_input_purpose(purpose: &str) -> bool {
    matches!(purpose, "execute" | "review" | "integrate")
}

fn forward_purpose(purpose: &str) -> bool {
    matches!(purpose, "agenda" | "review" | "unblock" | "integrate")
}

fn handoff_scope(job: &Job) -> Option<&Value> {
    let handoff = job.coordination.as_ref()?.get("handoff")?;
    if job.purpose == "agenda" {
        let prompt = assignment(job);
        if !prompt["task_id"].is_string()
            || matches!(
                prompt["source"].as_str(),
                Some("research" | "support" | "project_invitation" | "consultation")
            )
        {
            return None;
        }
    }
    Some(handoff)
}

fn can_forward(handoff: &Value, purpose: &str) -> bool {
    forward_purpose(purpose)
        && ["inputs", "children"].iter().all(|k| {
            handoff[*k]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        })
}

impl Coordination {
    pub fn parse(raw: &str, purpose: &str, host: Uuid) -> Option<Self> {
        let command: Self = serde_json::from_str(raw).ok()?;
        if let Self::RequestHire { role } = &command {
            return (matches!(purpose, "agenda" | "meeting") && role.valid()).then_some(command);
        }
        let valid = |s: &str| !s.trim().is_empty() && !s.contains('\0');
        if !matches!(
            purpose,
            "plan" | "execute" | "review" | "integrate" | "unblock" | "agenda"
        ) {
            return None;
        }
        match &command {
            Self::ShowProgress { outputs, progress }
                if matches!(purpose, "execute" | "integrate")
                    && valid(progress)
                    && valid_preview(outputs) =>
            {
                Some(command)
            }
            Self::RequestInspection {
                outputs,
                progress,
                question,
            } if matches!(purpose, "execute" | "integrate")
                && valid(progress)
                && valid_preview(outputs)
                && question
                    .as_deref()
                    .is_none_or(|q| valid(q) && q.chars().count() <= 500) =>
            {
                Some(command)
            }
            Self::ListInspections { progress, .. } if valid(progress) => Some(command),
            Self::InspectWork {
                task_id,
                snapshot,
                progress,
            } if !task_id.is_nil() && snapshot.is_none_or(|id| !id.is_nil()) && valid(progress) => {
                Some(command)
            }
            Self::InspectionFeedback {
                snapshot,
                feedback,
                progress,
            } if !snapshot.is_nil()
                && valid(feedback)
                && feedback.chars().count() <= 2000
                && valid(progress) =>
            {
                Some(command)
            }
            Self::RequestInput { request, progress }
                if request_purpose(purpose)
                    && valid(request)
                    && request.chars().count() <= 500
                    && valid(progress) =>
            {
                Some(command)
            }
            Self::RequestInputReview {
                source,
                submission,
                output,
                question,
                progress,
            } if review_input_purpose(purpose)
                && !source.is_nil()
                && *submission > 0
                && valid(output)
                && output.chars().count() <= crate::context::BRIEF_CHAR_LIMIT
                && valid(question)
                && question.chars().count() <= 500
                && valid(progress) =>
            {
                Some(command)
            }
            Self::ForwardInputs {
                task_id,
                inputs,
                progress,
            } if forward_purpose(purpose)
                && !task_id.is_nil()
                && !inputs.is_empty()
                && ForwardInput::valid_list(inputs)
                && valid(progress) =>
            {
                Some(command)
            }
            Self::UpdateIntroduction {
                introduction,
                expected,
                progress,
            } if purpose != "agenda"
                && crate::work_profile::valid_introduction(*expected, introduction)
                && valid(progress) =>
            {
                Some(command)
            }
            Self::RecallTeam {
                query,
                employee,
                progress,
                ..
            } if team_purpose(purpose)
                && !employee.is_some_and(|id| id == host || id.is_nil())
                && valid_team_query(query)
                && valid(progress) =>
            {
                Some(command)
            }
            Self::RememberColleague {
                employee,
                expected,
                note,
                progress,
            } if team_purpose(purpose)
                && *employee != host
                && !employee.is_nil()
                && valid_colleague_note(*expected, note)
                && valid(progress) =>
            {
                Some(command)
            }
            Self::InviteProject {
                employee,
                support_minutes,
                progress,
            } if *employee != host && *support_minutes != Some(0) && valid(progress) => {
                Some(command)
            }
            Self::ReadMaterial { progress, .. } if valid(progress) => Some(command),
            Self::ReadProjectGoal { source, progress }
                if purpose != "agenda"
                    && valid(progress)
                    && !matches!(source, GoalSource::Revision(v) if *v < 1) =>
            {
                Some(command)
            }
            Self::AcceptProject | Self::DeclineProject if purpose == "agenda" => Some(command),
            Self::RequestSupport {
                topic,
                recipients,
                materials,
                minutes,
                progress,
            } if purpose != "agenda"
                && *minutes > 0
                && !recipients.contains(&host)
                && valid(progress)
                && valid(topic)
                && !recipients.is_empty()
                && recipients
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == recipients.len()
                && crate::material::valid_ids(materials) =>
            {
                Some(command)
            }
            Self::CheckSupport | Self::DeclineSupport if purpose == "agenda" => Some(command),
            Self::RequestAccess { kind, .. }
                if !matches!(kind.as_str(), "material" | "environment") =>
            {
                None
            }
            Self::RequestHelp { request, progress }
            | Self::RequestAccess {
                request, progress, ..
            } if matches!(purpose, "execute" | "integrate")
                && valid(progress)
                && valid(request)
                && request.chars().count() <= 300 =>
            {
                Some(command)
            }
            Self::CancelPlan { progress, .. } if valid(progress) => Some(command),
            Self::Schedule { progress, .. } if valid(progress) => Some(command),
            Self::Message {
                recipient,
                body,
                progress,
            } if *recipient != host && valid(body) && valid(progress) => Some(command),
            Self::Meet {
                topic,
                invitees,
                materials,
                progress,
                ..
            } if valid(progress)
                && valid(topic)
                && crate::material::valid_ids(materials)
                && !invitees.is_empty()
                && !invitees.contains(&host)
                && invitees
                    .iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == invitees.len() =>
            {
                Some(command)
            }
            Self::AppendTask { progress, .. } if purpose == "integrate" && valid(progress) => {
                Some(command)
            }
            Self::ReportIssue {
                description,
                progress,
            } if purpose != "agenda" && valid(description) && valid(progress) => Some(command),
            Self::Iterate { progress, .. } if purpose == "integrate" && valid(progress) => {
                Some(command)
            }
            _ => None,
        }
    }
}

pub fn available(job: &Job) -> Vec<&'static str> {
    if let Some(study) = job.study() {
        return if study["remaining"] == 0 {
            vec![FINISH_STUDY]
        } else {
            vec![KNOWLEDGE, STUDY, FINISH_STUDY]
        };
    }
    if job.is_knowledge() {
        return vec![KNOWLEDGE, FINISH_KNOWLEDGE];
    }
    if is_preparation(job) {
        let mut choices = vec!["continue", "pause", "recall", "revisit", "done"];
        let work = assignment(job);
        if work["research"]["meeting_started"] != true {
            choices.push("request_delay");
        }
        if job
            .coordination
            .as_ref()
            .is_some_and(|c| c["project"].is_object())
        {
            choices.push("read_material");
        }
        return choices;
    }
    let mut result = Vec::new();
    if matches!(job.purpose.as_str(), "agenda" | "meeting")
        && assignment(job)["recruitment"].is_object()
    {
        result.push("request_hire");
    }
    if let Some(data) = &job.coordination {
        if job.purpose == "agenda" && assignment(job)["source"] == "project_invitation" {
            return vec!["accept_project", "decline_project"];
        }
        if job.purpose == "agenda" && assignment(job)["source"] == "support" {
            let mut actions = vec!["done", "decline_support", "message", "meet"];
            if assignment(job)["support_tools"] != true {
                actions.push("check_support");
            }
            return actions;
        }
        if matches!(job.purpose.as_str(), "agenda" | "execute") || team_purpose(&job.purpose) {
            result.push(OPEN_KNOWLEDGE);
            if data["study_exhausted"] != true
                && (job.purpose != "agenda"
                    || matches!(
                        assignment(job)["source"].as_str(),
                        Some("personal" | "initiative" | "duty")
                    ))
            {
                result.push(OPEN_STUDY);
            }
        }
        if job.purpose == "execute" || team_purpose(&job.purpose) {
            result.push(UPDATE_INTRODUCTION);
            if team_purpose(&job.purpose) && data["team"].is_object() {
                result.extend([RECALL_TEAM, REMEMBER_COLLEAGUE]);
            }
        }
        if let Some(inspection) = inspection_scope(job) {
            if can_share(job, inspection) {
                result.extend([SHOW_PROGRESS, REQUEST_INSPECTION]);
            }
            if can_inspect(inspection) {
                result.push(INSPECT_WORK);
            }
            if inspection["has_more"] == true
                || inspection["offset"].as_u64().unwrap_or_default() > 0
            {
                result.push(LIST_INSPECTIONS);
            }
            if inspection["current"].is_object() {
                result.push(INSPECTION_FEEDBACK);
            }
        }
        if let Some(handoff) = handoff_scope(job) {
            if request_purpose(&job.purpose) && handoff["can_request"] == true {
                result.push(REQUEST_INPUT);
            }
            if can_forward(handoff, &job.purpose) {
                result.push(FORWARD_INPUTS);
            }
        }
        if data["project"].is_object() {
            if job.purpose != "agenda" {
                result.extend(["request_support", "report_issue"]);
                if review_input_purpose(&job.purpose)
                    && data["accepted_inputs"]
                        .as_array()
                        .is_some_and(|v| !v.is_empty())
                {
                    result.push(REQUEST_INPUT_REVIEW);
                }
                if matches!(job.purpose.as_str(), "execute" | "integrate") {
                    result.push("request_access");
                }
                if data["project"]["goal"].is_object() {
                    result.push("read_project_goal");
                }
                if job.purpose == "integrate" {
                    result.push("append_task");
                }
            }
            result.push("read_material");
            if data["project"]["can_invite"] == true {
                result.push("invite_project");
            }
        }
        result.extend(["meet", "schedule", "cancel_plan", "message"]);
        if matches!(job.purpose.as_str(), "execute" | "integrate") {
            result.push("request_help");
        }
        if job.purpose == "integrate" {
            result.push("iterate");
        }
    }
    match job.purpose.as_str() {
        "agenda" => {
            result.push("done");
            if assignment(job)["source"] == "initiative" {
                result.push("idle");
            }
        }
        "kickoff" => result.push("done"),
        "meeting" => match assignment(job)["dialogue"].as_str() {
            Some("invite") => result.extend(["accept", "decline"]),
            Some("chair") => result.extend(["done", "end", "continue"]),
            Some("speak") => result.extend(["done", "resolved"]),
            _ if assignment(job)["opening"].is_string() => result.extend(["done", "follow_up"]),
            _ => result.push("done"),
        },
        _ => {}
    }
    result
}

fn assignment(job: &Job) -> Value {
    serde_json::from_str(&job.prompt).unwrap_or_default()
}

pub fn inspection_guide(job: &Job) -> String {
    let Some(inspection) = inspection_scope(job) else {
        return String::new();
    };
    let mut guide = String::new();
    if can_share(job, inspection) {
        guide.push_str(r#" 可展示阶段成果 {"action":"show_progress","outputs":{"交付项":"当前成果"},"progress":"进度"}，改用 request_inspection 可请负责人检查，可加 question（最多500字）。outputs 任选一项或多项 delivery_keys。申请后继续工作。inspection.requested 表示上级希望查看，feedback 是反馈。"#);
        guide.push_str(r#" 可用 {"workspace":"具体相对路径"} 展示文件或子目录。保存进度时，与交付项同名的工作文件可供直属负责人查看。"#);
    }
    if can_inspect(inspection) {
        guide.push_str(r#" 可主动查看 {"action":"inspect_work","task_id":"inspection.children 中的 task_id","progress":"进度"}，可加 snapshot 指定版本。"#);
    }
    if inspection["has_more"] == true || inspection["offset"].as_u64().unwrap_or_default() > 0 {
        guide.push_str(r#" 每页 12 项，用 {"action":"list_inspections","offset":12,"progress":"进度"} 跳过指定项数。"#);
    }
    if inspection["current"].is_object() {
        if inspection["current"]["unavailable"].is_array() {
            guide.push_str(" unavailable 里的成果暂时无法打开，请勿据此判断质量，其他工作可继续。");
        }
        guide.push_str(r#" 可回复 {"action":"inspection_feedback","snapshot":"inspection.current.snapshot","feedback":"给员工的意见，最多2000字","progress":"进度"}。"#);
    }
    if job.purpose == "agenda" && inspection["reminder"] == true {
        guide.push_str(r#" 可用 {"action":"done"} 结束检查提醒。"#);
    }
    if !guide.is_empty() {
        guide.push_str(" 检查不等于交付或验收，每次只选一个动作。");
    }
    guide
}

pub fn handoff_guide(job: &Job) -> String {
    let Some(handoff) = handoff_scope(job) else {
        return String::new();
    };
    let mut guide = String::new();
    if request_purpose(&job.purpose) && handoff["can_request"] == true {
        guide.push_str(r#" 缺资料可主动向派工负责人索取 {"action":"request_input","request":"需要什么、用途，最多500字","progress":"当前进度"}。请求后可继续独立工作。"#);
    }
    let has_inputs = handoff["inputs"].as_array().is_some_and(|v| !v.is_empty());
    let planning = job.purpose == "plan" && has_inputs;
    let forwarding = can_forward(handoff, &job.purpose);
    if has_inputs {
        guide.push_str(" handoff.inputs 的 ready 表示资料是否就绪。execute 开工必需，delivery 可先探索、正式交付前核对实际版本，reference 仅供参考。");
    }
    if planning || forwarding {
        guide.push_str(" 仅从 handoff.inputs 选接收人需要的资料，未到也可安排。");
        if planning {
            guide.push_str(r#" 可在工作包中写 "forward_inputs":[{"name":"输入名","required_at":"delivery"}]。整包原样委派自动继承开工输入。"#);
        }
        if forwarding {
            guide.push_str(r#" 可按需补发 {"action":"forward_inputs","task_id":"handoff.children 中的 task_id","inputs":[{"name":"输入名","required_at":"delivery"}],"progress":"当前进度"}。"#);
        }
    }
    if job.purpose == "agenda" && handoff["reminder"] == true {
        guide.push_str(r#" handoff.unassigned 提醒尚未转交的输入，requests 是员工索取资料的请求。自行判断，可留给自己整合，或直接回复 {"action":"done"} 结束提醒，无需说明理由。"#);
    }
    guide
}

pub fn people_guide(actions: &[&str]) -> String {
    if !actions.contains(&UPDATE_INTRODUCTION) {
        return String::new();
    }
    let mut guide = String::from(
        r#" 可自主更新本人专业介绍 {"action":"update_introduction","introduction":"专长，最多320字，空串清除","expected":0,"progress":"公开进度"}，expected 填 my_profile.introduction_version。"#,
    );
    if actions.contains(&RECALL_TEAM) {
        guide.push_str(r#" team.members 是可派工名单的一页，空页可换词或翻页，先前查到且仍获授权的任职 UUID 仍可用。按需查 {"action":"recall_team","query":"关键词","offset":0,"progress":"公开进度"}，query 最多120字，留空浏览，offset 为跳过人数。大通讯录也按此查找，能联系不代表能派工。指定 employee 为任职 UUID 可读完整自述、本人私有合作记忆 note 和获准的工作记录。可单独用 {"action":"remember_colleague","employee":"任职 UUID","expected":0,"note":"完整经验，最多480字，空串清除","progress":"公开进度"} 替换笔记，expected 填该成员的 version，注意 note_truncated 表示仅见摘要。派工和验收均无需先查询或写记忆。勿对外披露私人信息。"#);
    }
    guide
}

pub fn is_coordination(job: &Job, raw: &str) -> bool {
    (job.coordination.is_some() || job.purpose == "meeting")
        && matches!(
            serde_json::from_str::<Value>(raw)
                .ok()
                .as_ref()
                .and_then(|v| v["action"].as_str()),
            Some(
                "request_hire"
                    | SHOW_PROGRESS
                    | REQUEST_INSPECTION
                    | INSPECT_WORK
                    | LIST_INSPECTIONS
                    | INSPECTION_FEEDBACK
                    | REQUEST_INPUT
                    | REQUEST_INPUT_REVIEW
                    | FORWARD_INPUTS
                    | OPEN_STUDY
                    | STUDY
                    | FINISH_STUDY
                    | OPEN_KNOWLEDGE
                    | KNOWLEDGE
                    | FINISH_KNOWLEDGE
                    | UPDATE_INTRODUCTION
                    | RECALL_TEAM
                    | REMEMBER_COLLEAGUE
                    | "accept_project"
                    | "decline_project"
                    | "invite_project"
                    | "read_material"
                    | "read_project_goal"
                    | "meet"
                    | "iterate"
                    | "append_task"
                    | "report_issue"
                    | "schedule"
                    | "cancel_plan"
                    | "message"
                    | "request_support"
                    | "check_support"
                    | "decline_support"
                    | "request_help"
                    | "request_access"
            )
        )
}

pub fn decision(job: &Job, raw: &str) -> Option<(Outcome, String)> {
    let data: Value = serde_json::from_str(raw).ok()?;
    let action = data["action"].as_str()?;
    if !available(job).contains(&action) {
        return None;
    }
    if matches!(action, OPEN_KNOWLEDGE | OPEN_STUDY) || job.is_knowledge() {
        crate::knowledge::Reading::parse(raw)?;
        return Some((Outcome::Coordinate, raw.into()));
    }
    if is_preparation(job) {
        let command = Preparation::parse(raw)?;
        return Some(if let Preparation::Done { progress } = command {
            (Outcome::Done, progress)
        } else {
            (Outcome::Coordinate, raw.into())
        });
    }
    if is_coordination(job, raw) {
        let uuid = |v: &Value| v.as_str().and_then(|s| Uuid::parse_str(s).ok());
        let child = |scope: &Value, id: Uuid| {
            scope["children"]
                .as_array()
                .is_some_and(|children| children.iter().any(|c| uuid(&c["task_id"]) == Some(id)))
        };
        match Coordination::parse(raw, &job.purpose, job.employment.into_uuid())? {
            Coordination::ShowProgress { outputs, .. }
            | Coordination::RequestInspection { outputs, .. } => {
                let prompt = assignment(job);
                let keys = prompt["delivery_keys"].as_array()?;
                if !outputs.keys().all(|k| keys.iter().any(|v| v == k.as_str())) {
                    return None;
                }
            }
            Coordination::InspectWork { task_id, .. }
                if !child(inspection_scope(job)?, task_id) =>
            {
                return None;
            }
            Coordination::InspectionFeedback { snapshot, .. }
                if uuid(&inspection_scope(job)?["current"]["snapshot"]) != Some(snapshot) =>
            {
                return None;
            }
            Coordination::RequestInputReview {
                source,
                submission,
                output,
                ..
            } => {
                let inputs = job.coordination.as_ref()?["accepted_inputs"].as_array()?;
                if !inputs.iter().any(|i| {
                    uuid(&i["source"]) == Some(source)
                        && i["submission"] == submission
                        && i["output"] == output
                }) {
                    return None;
                }
            }
            Coordination::ForwardInputs {
                task_id, inputs, ..
            } => {
                let handoff = handoff_scope(job)?;
                if !child(handoff, task_id) || !inputs.iter().all(|i| i.offered(handoff)) {
                    return None;
                }
            }
            _ => {}
        }
        return Some((Outcome::Coordinate, raw.into()));
    }
    if action == "done"
        && job.purpose == "agenda"
        && (handoff_scope(job).is_some_and(|h| h["reminder"] == true)
            || inspection_scope(job).is_some_and(|i| i["reminder"] == true))
        && data.as_object()?.len() == 1
    {
        return Some((Outcome::Done, String::new()));
    }
    if action == "idle" {
        return Some((Outcome::Done, String::new()));
    }
    if job.purpose == "meeting" {
        if let Some(phase) = assignment(job)["dialogue"].as_str() {
            let reply = crate::meeting::dialogue_reply(phase, raw)?;
            return Some((Outcome::Done, reply.to_string()));
        }
    }
    let text = data["progress"].as_str()?.trim();
    let outcome = if action == "follow_up" {
        Outcome::FollowUp
    } else {
        Outcome::Done
    };
    (!text.is_empty() && !text.contains('\0')).then(|| (outcome, text.to_owned()))
}

#[test]
fn input_review_checks_the_offered_source_version_and_output() {
    use serde_json::json;
    let source = Uuid::new_v4();
    let mut job = Job {
        id: Uuid::new_v4(),
        employment: ai_company_domain::EmploymentId::generate(),
        coordination: Some(json!({"project": {}, "accepted_inputs": [
            {"source":source,"submission":3,"output":"answer"}
        ]})),
        images: vec![],
        name: String::new(),
        position: String::new(),
        prompt: "{}".into(),
        progress: String::new(),
        purpose: "plan".into(),
        steps: 0,
    };
    let command = json!({"action":REQUEST_INPUT_REVIEW, "source":source, "submission":3,
        "output":"answer","question":"请确认计算假设","progress":"等待核对"});
    let raw = command.to_string();
    assert!(decision(&job, &raw).is_none());
    for phase in ["review", "integrate", "execute"] {
        job.purpose = phase.into();
        assert!(matches!(
            decision(&job, &raw),
            Some((Outcome::Coordinate, _))
        ));
    }
    for (field, value) in [
        ("source", json!(Uuid::new_v4())),
        ("submission", json!(2)),
        ("output", json!("other")),
        ("question", json!(" ")),
        ("question", json!("字".repeat(501))),
        ("recipients", json!([Uuid::new_v4()])),
    ] {
        let mut invalid = command.clone();
        invalid[field] = value;
        assert!(decision(&job, &invalid.to_string()).is_none());
    }
    job.coordination.as_mut().unwrap()["accepted_inputs"] = json!([]);
    assert!(!available(&job).contains(&REQUEST_INPUT_REVIEW));
}
