//! 领域错误。

use thiserror::Error;

use crate::organization::EmploymentStatus;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DomainError {
    #[error("department cannot be its own parent")]
    SelfParent,

    #[error("ended employment cannot change manager")]
    EndedEmployment,

    #[error("version must be positive")]
    InvalidVersion,

    #[error("invalid employment status transition: {from:?} -> {to:?}")]
    InvalidEmploymentTransition {
        from: EmploymentStatus,
        to: EmploymentStatus,
    },

    #[error("employment cannot name itself as its manager")]
    SelfManager,

    #[error("ended employment must carry ended_at")]
    MissingEndedAt,

    #[error("active or suspended employment must not carry ended_at")]
    UnexpectedEndedAt,

    #[error("ended_at must not be earlier than joined_at")]
    EndedBeforeJoined,
}
