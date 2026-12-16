//! 健康检查端口。

use async_trait::async_trait;
use thiserror::Error;

#[derive(Debug, Error)]
#[error("readiness check failed: {message}")]
pub struct HealthError {
    message: String,
}

impl HealthError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

#[async_trait]
pub trait HealthProbe: Send + Sync {
    async fn check(&self) -> Result<(), HealthError>;
}
