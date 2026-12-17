//! 第一阶段的纯领域模型。
//!
//! 本 crate 不依赖 HTTP、数据库、异步运行时或序列化框架。

pub mod approval;
pub mod calendar;
pub mod document;
pub mod error;
pub mod identity;
pub mod memory;
pub mod message;
pub mod organization;
pub mod requirement;
pub mod task;

pub use error::DomainError;
pub use identity::{AgentId, CompanyId, DepartmentId, EmploymentId, HumanId, PositionId};
pub use organization::{
    Agent, Company, Department, Employment, EmploymentSnapshot, EmploymentStatus, EntityStatus,
    Position,
};
