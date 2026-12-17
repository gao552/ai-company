//! 第一阶段的纯领域模型。
//!
//! 本 crate 不依赖 HTTP、数据库、异步运行时或序列化框架。

pub mod approval;
pub mod error;
pub mod identity;
pub mod organization;

pub use error::DomainError;
pub use identity::{AgentId, CompanyId, DepartmentId, EmploymentId, HumanId, PositionId};
pub use organization::{
    Agent, Company, Department, Employment, EmploymentSnapshot, EmploymentStatus, EntityStatus,
    Position,
};
