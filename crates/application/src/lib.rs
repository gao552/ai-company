//! 应用层端口与后续用例边界。

pub mod action;
pub mod agenda;
pub mod approval;
pub mod calendar;
pub mod context;
pub mod delivery;
pub mod document;
pub mod employee;
pub mod health;
pub mod inspection;
pub mod knowledge;
pub mod material;
pub mod meeting;
pub mod memory;
pub mod message;
pub mod organization;
pub mod ports;
pub mod project;
pub mod request;
pub mod runtime;
pub mod study;
pub mod task;
pub mod training_archive;
pub mod work_profile;

pub use health::{HealthError, HealthProbe};
