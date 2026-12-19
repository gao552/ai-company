//! Employee commands are shared by the HTTP work queue and model adapters.
//! The caller supplies only a decision. The authenticated job determines scope.
use crate::runtime::{Job, Outcome};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

/// Only the topic travels with the invitation. Progress stays with the caller.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Coordination {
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
    Iterate {
        task_id: Uuid,
        progress: String,
    },
}

impl Coordination {
    pub fn parse(raw: &str, purpose: &str, host: Uuid) -> Option<Self> {
        let command: Self = serde_json::from_str(raw).ok()?;
        let valid = |s: &str| !s.trim().is_empty() && !s.contains('\0');
        if !matches!(
            purpose,
            "plan" | "execute" | "review" | "integrate" | "unblock" | "agenda"
        ) {
            return None;
        }
        match &command {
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
            Self::Iterate { progress, .. } if purpose == "integrate" && valid(progress) => {
                Some(command)
            }
            _ => None,
        }
    }
}

pub fn available(job: &Job) -> Vec<&'static str> {
    let mut result = Vec::new();
    if job.coordination.is_some() {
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

pub fn is_coordination(job: &Job, raw: &str) -> bool {
    job.coordination.is_some()
        && matches!(
            serde_json::from_str::<Value>(raw)
                .ok()
                .as_ref()
                .and_then(|v| v["action"].as_str()),
            Some("meet" | "iterate" | "schedule" | "cancel_plan" | "message" | "request_help")
        )
}

pub fn decision(job: &Job, raw: &str) -> Option<(Outcome, String)> {
    let data: Value = serde_json::from_str(raw).ok()?;
    let action = data["action"].as_str()?;
    if !available(job).contains(&action) {
        return None;
    }
    if is_coordination(job, raw) {
        Coordination::parse(raw, &job.purpose, job.employment.into_uuid())?;
        return Some((Outcome::Coordinate, raw.into()));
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
