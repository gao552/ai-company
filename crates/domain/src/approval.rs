//! 审批与执行分离，终态不能再次执行。
pub use crate::identity::{ApprovalId, PolicyId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Approved,
    Rejected,
    Withdrawn,
    Cancelled,
    Executing,
    Executed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Approve,
    Reject,
    Withdraw,
    Cancel,
    Execute,
    Succeed,
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub status: Status,
    pub step: i32,
    pub total: i32,
}

impl Progress {
    pub fn next(self, decision: Decision) -> Option<Self> {
        use Decision::*;
        use Status::*;
        let status = match (self.status, decision) {
            (Pending, Approve) if self.step < self.total => {
                return Some(Self {
                    step: self.step + 1,
                    ..self
                })
            }
            (Pending, Approve) => Approved,
            (Pending, Reject) => Rejected,
            (Pending, Withdraw) => Withdrawn,
            (Pending, Cancel) => Cancelled,
            (Approved | Failed, Execute) => Executing,
            (Executing, Succeed) => Executed,
            (Executing, Fail) => Failed,
            _ => return None,
        };
        Some(Self { status, ..self })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered_review_and_retry() {
        use Decision::*;
        let first = Progress {
            status: Status::Pending,
            step: 1,
            total: 2,
        };
        let second = first.next(Approve).unwrap();
        assert_eq!(second.step, 2);
        assert!(second.next(Execute).is_none());
        for d in [Reject, Withdraw, Cancel] {
            let closed = first.next(d).unwrap();
            assert!(closed.next(Approve).is_none());
            assert!(closed.next(Execute).is_none());
        }
        let running = second.next(Approve).unwrap().next(Execute).unwrap();
        assert!(running.next(Execute).is_none());
        let retry = running.next(Fail).unwrap().next(Execute).unwrap();
        assert!(retry.next(Succeed).unwrap().next(Execute).is_none());
    }
}
