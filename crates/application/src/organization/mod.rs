//! 单公司组织管理。调用方从可信上下文传入人类身份，事务内验证所有权。

mod approvals;
mod execution;
pub use execution::Execution;
mod departments;
use crate::approval::ApprovalRepository;
mod employees;
mod positions;
mod reporting;
mod succession;
pub use reporting::ManagerChange;
pub use succession::{Departure, Succession};

pub use employees::{Assignment, EmployeeDetail, EmployeeProfile};

use crate::ports::{Actor, AuditEntry, OrganizationStore, OrganizationTransaction, StoreError};
use ai_company_domain::{Company, CompanyId, Department, EntityStatus, HumanId};
use chrono::Utc;
pub use departments::DepartmentNode;
use serde_json::{json, Value};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum OrganizationError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("an active human owner is required")]
    Forbidden,
    #[error("approval required")]
    ApprovalRequired,
    #[error("invalid approval or policy")]
    InvalidApproval,
    #[error("approval or policy not found")]
    ApprovalNotFound,
    #[error("approval transition not allowed")]
    InvalidTransition,
    #[error("name or title cannot be blank")]
    BlankName,
    #[error(transparent)]
    InvalidEmployment(#[from] ai_company_domain::DomainError),
    #[error("employee not found")]
    AgentNotFound,
    #[error("employment not found")]
    EmploymentNotFound,
    #[error("profile edits require an unended employment")]
    NoCurrentEmployment,
    #[error("manager must have an active employment")]
    InactiveManager,
    #[error("an active root leader must remain in the root department")]
    InvalidRootLeader,
    #[error("invalid successor")]
    InvalidSuccessor,
    #[error("reporting cycle")]
    ReportingCycle,
    #[error("empty batch or repeated employment")]
    InvalidBatch,
    #[error("reassign direct reports first")]
    HasReports,
    #[error("replace or clear the department leader first")]
    DepartmentLeader,
    #[error("department leader must be an active member")]
    InvalidDepartmentLeader,
    #[error("department not found")]
    DepartmentNotFound,
    #[error("position not found")]
    PositionNotFound,
    #[error("archived resources cannot be used or changed")]
    Archived,
    #[error("the root department cannot be changed")]
    InvalidRoot,
    #[error("department hierarchy would contain a cycle")]
    DepartmentCycle,
    #[error("archive blocked by organization constraints")]
    ArchiveBlocked,
}

type Result<T> = std::result::Result<T, OrganizationError>;

pub struct OrganizationService<'a, S> {
    store: &'a S,
    human: HumanId,
    approved_action: Option<&'a str>,
}

fn name(input: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(OrganizationError::BlankName);
    }
    Ok(trimmed.to_owned())
}

fn editable(status: EntityStatus, version: i32, expected: i32) -> Result<()> {
    if version != expected {
        return Err(StoreError::StaleVersion.into());
    }
    if !status.is_active() {
        return Err(OrganizationError::Archived);
    }
    Ok(())
}

impl<'a, S: OrganizationStore> OrganizationService<'a, S> {
    pub fn new(store: &'a S, human: HumanId) -> Self {
        Self {
            store,
            human,
            approved_action: None,
        }
    }

    async fn owner_transaction(&self) -> Result<(S::Transaction, Company)> {
        let mut tx = self.store.begin().await?;
        let company = tx.company().await?.ok_or(StoreError::NotInitialized)?;
        if self.human != company.owner_id || !tx.active_human(self.human).await? {
            return Err(OrganizationError::Forbidden);
        }
        Ok((tx, company))
    }

    async fn record(
        &self,
        mut tx: S::Transaction,
        action: &str,
        target_type: &str,
        target_id: Uuid,
        before: Option<Value>,
        after: Value,
    ) -> Result<()> {
        if self.approved_action != Some(action)
            && approvals::ACTIONS.contains(&action)
            && tx.policy(action).await?.is_some_and(|p| p.required)
        {
            return Err(OrganizationError::ApprovalRequired);
        }
        tx.append_audit(&AuditEntry {
            actor: Actor::Human(self.human),
            action: action.into(),
            target_type: target_type.into(),
            target_id,
            before,
            after: Some(after),
            reason: None,
            request_id: self.store.request_id(),
        })
        .await?;
        self.store.finish(tx).await?;
        Ok(())
    }

    pub async fn initialize(
        &self,
        company_name: &str,
        description: &str,
        root_name: &str,
    ) -> Result<(Company, Department)> {
        let mut tx = self.store.begin().await?;
        if !tx.active_human(self.human).await? {
            return Err(OrganizationError::Forbidden);
        }
        if tx.company().await?.is_some() {
            return Err(StoreError::CompanyExists.into());
        }
        let now = Utc::now();
        let company = tx
            .insert_company(&Company {
                id: CompanyId::generate(),
                owner_id: self.human,
                name: name(company_name)?,
                description: description.into(),
                status: EntityStatus::Active,
                version: 1,
                created_at: now,
                updated_at: now,
            })
            .await?;
        let root = tx
            .insert_department(&departments::new_department(None, root_name, "")?)
            .await?;
        self.record(tx,"company.initialized","company",company.id.into_uuid(),None,json!({
            "name":company.name,"description":company.description,"owner_id":self.human.to_string(),
            "version":company.version,"root_department":departments::snapshot(&root)
        })).await?;
        Ok((company, root))
    }

    pub async fn audits(&self, page: crate::ports::Page) -> Result<Vec<crate::ports::AuditRecord>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let records = tx.audits(page).await?;
        self.store.finish(tx).await?;
        Ok(records)
    }

    pub async fn company(&self) -> Result<Company> {
        let (tx, company) = self.owner_transaction().await?;
        self.store.finish(tx).await?;
        Ok(company)
    }
}
