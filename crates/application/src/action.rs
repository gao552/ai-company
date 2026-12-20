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
    RequestInput {
        request: String,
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

const UPDATE_INTRODUCTION: &str = "update_introduction";
const RECALL_TEAM: &str = "recall_team";
const REMEMBER_COLLEAGUE: &str = "remember_colleague";
const REQUEST_INPUT: &str = "request_input";
const FORWARD_INPUTS: &str = "forward_inputs";
pub const STANDALONE_ACTIONS: &[&str] = &[
    UPDATE_INTRODUCTION,
    RECALL_TEAM,
    REMEMBER_COLLEAGUE,
    REQUEST_INPUT,
    FORWARD_INPUTS,
];

fn request_purpose(purpose: &str) -> bool {
    matches!(purpose, "plan" | "execute" | "integrate" | "agenda")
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
            Self::RequestInput { request, progress }
                if request_purpose(purpose)
                    && valid(request)
                    && request.chars().count() <= 500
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
            Self::RequestHelp { request, progress }
                if matches!(purpose, "execute" | "integrate")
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
        if job.purpose == "execute" || team_purpose(&job.purpose) {
            result.push(UPDATE_INTRODUCTION);
            if team_purpose(&job.purpose) && data["team"].is_object() {
                result.extend([RECALL_TEAM, REMEMBER_COLLEAGUE]);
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
                    | REQUEST_INPUT
                    | FORWARD_INPUTS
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
            )
        )
}

pub fn decision(job: &Job, raw: &str) -> Option<(Outcome, String)> {
    let data: Value = serde_json::from_str(raw).ok()?;
    let action = data["action"].as_str()?;
    if !available(job).contains(&action) {
        return None;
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
        if let Coordination::ForwardInputs {
            task_id, inputs, ..
        } = Coordination::parse(raw, &job.purpose, job.employment.into_uuid())?
        {
            let handoff = handoff_scope(job)?;
            let child = handoff["children"].as_array()?.iter().any(|c| {
                c["task_id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) == Some(task_id)
            });
            if !child || !inputs.iter().all(|i| i.offered(handoff)) {
                return None;
            }
        }
        return Some((Outcome::Coordinate, raw.into()));
    }
    if action == "done"
        && job.purpose == "agenda"
        && handoff_scope(job).is_some_and(|h| h["reminder"] == true)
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
