//! SQLx/PostgreSQL 持久化实现。

mod activity;
mod agenda;
mod approval;
mod autonomous;
mod calendar;
mod credentials;
mod delivery;
mod dialogue;
mod document;
mod employee;
mod handoff;
mod input_delivery;
mod input_reminders;
mod input_transfer;
mod inspection;
mod inspection_access;
mod iteration;
mod knowledge;
mod material;
mod meeting;
mod memory;
mod message;
mod operations;
mod preparation;
mod project;
mod repository;
mod reuse;
mod runtime;
mod support;
mod task;
mod team_memory;
mod training;
mod work_profile;

pub use repository::PgOrganization;

use std::path::Path;

use ai_company_application::{HealthError, HealthProbe};
use async_trait::async_trait;
use sqlx::{postgres::PgPoolOptions, PgPool};

#[derive(Clone)]
pub struct Database {
    pool: PgPool,
    attempt: Option<uuid::Uuid>,
    study_tools: Option<std::sync::Arc<dyn ai_company_application::study::StudyTools>>,
    study_limit: i32,
    training_root: Option<std::path::PathBuf>,
    occupied: operations::Occupied,
    outputs: Option<std::sync::Arc<dyn ai_company_application::delivery::OutputStore>>,
    embeddings: Option<std::sync::Arc<dyn ai_company_application::knowledge::Embeddings>>,
}

impl Database {
    pub async fn connect(database_url: &str, max_connections: u32) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(database_url)
            .await?;

        Ok(Self {
            pool,
            attempt: None,
            outputs: None,
            embeddings: None,
            study_tools: None,
            study_limit: ai_company_application::study::DEFAULT_STUDY_TURNS,
            training_root: None,
            occupied: Default::default(),
        })
    }

    pub fn with_study_tools(
        mut self,
        tools: std::sync::Arc<dyn ai_company_application::study::StudyTools>,
        limit: i32,
    ) -> Self {
        self.study_tools = Some(tools);
        self.study_limit = limit;
        self
    }

    pub fn with_training_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.training_root = root;
        self
    }

    pub fn with_embeddings(
        mut self,
        embeddings: Option<std::sync::Arc<dyn ai_company_application::knowledge::Embeddings>>,
    ) -> Self {
        self.embeddings = embeddings;
        self
    }

    pub fn with_output_store(
        mut self,
        store: std::sync::Arc<dyn ai_company_application::delivery::OutputStore>,
    ) -> Self {
        self.outputs = Some(store);
        self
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
