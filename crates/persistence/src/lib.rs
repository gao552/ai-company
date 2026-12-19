//! SQLx/PostgreSQL 持久化实现。

mod agenda;
mod approval;
mod autonomous;
mod calendar;
mod credentials;
mod delivery;
mod dialogue;
mod document;
mod employee;
mod material;
mod meeting;
mod memory;
mod message;
mod repository;
mod runtime;
mod task;
mod work_profile;

pub use repository::PgOrganization;

use std::path::Path;

use ai_company_application::{HealthError, HealthProbe};
use async_trait::async_trait;
use sqlx::{postgres::PgPoolOptions, PgPool};

#[derive(Clone)]
pub struct Database {
    pool: PgPool,
}

impl Database {
    pub async fn connect(database_url: &str, max_connections: u32) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(database_url)
            .await?;

        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn ping(&self) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn migrate(
        &self,
        migrations_dir: impl AsRef<Path>,
    ) -> Result<(), sqlx::migrate::MigrateError> {
        let migrator = sqlx::migrate::Migrator::new(migrations_dir.as_ref()).await?;
        migrator.run(&self.pool).await?;
        Ok(())
    }
}

#[async_trait]
impl HealthProbe for Database {
    async fn check(&self) -> Result<(), HealthError> {
        self.ping()
            .await
            .map_err(|error| HealthError::new(error.to_string()))
    }
}
