use crate::{identity::TaskId, EmploymentId, HumanId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Participant {
    Human(HumanId),
    Employee(EmploymentId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Proposed,
    Declined,
    Working,
    Blocked,
    Submitted,
    Completed,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Proposed => "proposed",
            Self::Declined => "declined",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Submitted => "submitted",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug)]
pub struct Amendment {
    pub objective: String,
    pub criteria: String,
}

#[derive(Debug)]
pub struct Task {
    pub pending_kickoff: Option<crate::calendar::Kickoff>,
    pub id: TaskId,
    pub parent: Option<TaskId>,
    pub reviewer: Participant,
    pub objective: String,
    pub criteria: String,
    pub amendment: Option<Amendment>,
    pub candidate: Option<EmploymentId>,
    pub assignee: Option<EmploymentId>,
    pub state: State,
    pub delivery: Option<String>,
    pub dependencies: Vec<TaskId>,
    pub version: i32,
}

pub enum Action {
    RecordKickoff(String),
    Discuss(String),
    Revise {
        objective: String,
        criteria: String,
        candidate: EmploymentId,
    },
    Accept,
    Decline(String),
    OfferTransfer(EmploymentId),
    CancelTransfer,
    Block(String),
    Resolve(String),
    Resume,
    Submit(String),
    Return(String),
    Approve(Option<String>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum TransitionError {
    KickoffRequired,
    Forbidden,
    Invalid,
    Unfinished,
}

impl Task {
    pub fn visible_to(&self, actor: Participant) -> bool {
        actor == self.reviewer
            || matches!(actor,Participant::Employee(id) if self.candidate==Some(id)||self.assignee==Some(id))
    }

    pub fn apply(
        &mut self,
        actor: Participant,
        action: Action,
        unfinished: bool,
    ) -> Result<(&'static str, String), TransitionError> {
        use Action::*;
        use State::*;
        use TransitionError::*;
        let reviewer = actor == self.reviewer;
        let owner = matches!(actor,Participant::Employee(id) if self.assignee==Some(id));
        let invited = matches!(actor,Participant::Employee(id) if self.candidate==Some(id));
        if !self.visible_to(actor) {
            return Err(Forbidden);
        }
        if self.state == Completed {
            return Err(Invalid);
        }
        let active = matches!(self.state, Working | Blocked);
        let mut note = String::new();
        let event = match action {
            RecordKickoff(minutes)
                if active
                    && owner
                    && self.pending_kickoff.is_some()
                    && !minutes.trim().is_empty() =>
            {
                self.pending_kickoff = None;
                note = minutes;
                "kickoff_minutes"
            }
            Discuss(text) if !text.trim().is_empty() => {
                note = text;
                "discuss"
            }
            Revise {
                objective,
                criteria,
                candidate,
            } if reviewer
                && (self.assignee.is_none()
                    || (active
                        && self.assignee == Some(candidate)
                        && self.candidate.is_none()))
                && !objective.trim().is_empty()
                && !objective.contains('\0')
                && !criteria.contains('\0')
                && self.reviewer != Participant::Employee(candidate) =>
            {
                if active {
                    self.amendment = Some(Amendment {
                        objective,
                        criteria,
                    });
                    "offer_amendment"
                } else {
                    self.objective = objective;
                    self.criteria = criteria;
                    self.candidate = Some(candidate);
                    self.state = Proposed;
                    "revise"
                }
            }
            Accept if owner => {
                let amendment = self.amendment.take().ok_or(Invalid)?;
                self.objective = amendment.objective;
                self.criteria = amendment.criteria;
                "accept_amendment"
            }
            Decline(reason) if owner && self.amendment.is_some() && !reason.trim().is_empty() => {
                self.amendment = None;
                note = reason;
                "decline_amendment"
            }
            Accept if invited => {
                self.assignee = self.candidate.take();
                self.state = Working;
                "accept"
            }
            Decline(reason) if invited && !reason.trim().is_empty() => {
                self.candidate = None;
                if self.assignee.is_none() {
                    self.state = Declined;
                }
                note = reason;
                "decline"
            }
            OfferTransfer(next)
                if reviewer
                    && active
                    && self.candidate.is_none()
                    && self.amendment.is_none()
                    && self.assignee != Some(next)
                    && self.reviewer != Participant::Employee(next) =>
            {
                self.candidate = Some(next);
                "offer_transfer"
            }
            CancelTransfer if reviewer && active && self.candidate.is_some() => {
                self.candidate = None;
                "cancel_transfer"
            }
            Block(reason) if owner && self.state == Working && !reason.trim().is_empty() => {
                self.state = Blocked;
                note = reason;
                "block"
            }
            Resolve(reply) if reviewer && self.state == Blocked && !reply.trim().is_empty() => {
                self.state = Working;
                note = reply;
                "resolve"
            }
            Resume if owner && self.state == Blocked => {
                self.state = Working;
                "resume"
            }
            Submit(output) if owner && self.state == Working && !output.trim().is_empty() => {
                if self.pending_kickoff.is_some() {
                    return Err(KickoffRequired);
                }
                if unfinished {
                    return Err(Unfinished);
                }
                self.delivery = Some(output);
                self.amendment = None;
                self.candidate = None;
                self.state = Submitted;
                "submit"
            }
            Return(reason) if reviewer && self.state == Submitted && !reason.trim().is_empty() => {
                self.delivery = None;
                self.state = Working;
                note = reason;
                "return"
            }
            Approve(feedback) if reviewer && self.state == Submitted => {
                note = feedback.unwrap_or_default();
                if note.contains('\0') {
                    return Err(Invalid);
                }
                self.state = Completed;
                "approve"
            }
            _ => return Err(Invalid),
        };
        self.version += 1;
        Ok((event, note))
    }
}
