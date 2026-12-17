//! 应用层端口与后续用例边界。

pub mod approval;
pub mod health;
pub mod organization;
pub mod ports;
pub mod request;

pub use health::{HealthError, HealthProbe};
