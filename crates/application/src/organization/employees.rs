use super::{name, OrganizationError as Error, OrganizationService, Result};
use crate::ports::{
    EmploymentFilter, OrganizationStore, OrganizationTransaction, Page, StoreError,
};
use ai_company_domain::{
    Agent, AgentId, DepartmentId, Employment, EmploymentId, EmploymentStatus, PositionId,
};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashSet;

pub struct EmployeeProfile {
    pub name: String,
    pub biography: String,
    pub personality: String,
}

#[derive(Debug, Clone, Copy)]
pub struct Assignment {
    pub department_id: DepartmentId,
    pub position_id: PositionId,
    pub manager_id: Option<EmploymentId>,
}

#[derive(Debug)]
pub struct EmployeeDetail {
    pub agent: Agent,
    pub current: Option<Employment>,
}

fn profile_snapshot(a: &Agent) -> Value {
    json!({"id":a.id.to_string(),"name":a.name,"biography":a.biography,
        "personality":a.personality,"version":a.version})
}

pub(super) fn snapshot(e: &Employment) -> Value {
    let s = e.snapshot();
    let status = match s.status {
        EmploymentStatus::Active => "active",
        EmploymentStatus::Suspended => "suspended",
        EmploymentStatus::Ended => "ended",
    };
    json!({"id":s.id.to_string(),"agent_id":s.agent_id.to_string(),
        "department_id":s.department_id.to_string(),"position_id":s.position_id.to_string(),
        "manager_employment_id":s.manager_employment_id.map(|id|id.to_string()),
        "status":status,"version":s.version,"joined_at":s.joined_at.to_rfc3339(),
        "ended_at":s.ended_at.map(|t|t.to_rfc3339())})
}

async fn validate_assignment(tx: &mut impl OrganizationTransaction, e: &Employment) -> Result<()> {
    let s = e.snapshot();
    let dept = tx
        .department(s.department_id)
        .await?
        .ok_or(Error::DepartmentNotFound)?;
    let position = tx
        .position(s.position_id)
        .await?
        .ok_or(Error::PositionNotFound)?;
    if !dept.status.is_active() || !position.status.is_active() {
        return Err(Error::Archived);
    }
    let root = tx.active_root().await?;
    if s.manager_employment_id.is_none() {
        if dept.parent_id.is_some() {
            return Err(Error::InvalidRootLeader);
        }
        if e.is_active() && root.is_some_and(|id| id != s.id) {
            return Err(StoreError::RootLeaderConflict.into());
        }
        return Ok(());
    }

    // 只沿候选上级链检查，避免将员工移动到自己的下属下面。
    let mut visited = HashSet::from([s.id]);
    let mut next = s.manager_employment_id;
    while let Some(id) = next {
        if !visited.insert(id) {
            return Err(Error::ReportingCycle);
        }
        let manager = tx.employment(id).await?.ok_or(Error::InactiveManager)?;
        if !manager.is_active() {
            return Err(Error::InactiveManager);
        }
        next = manager.snapshot().manager_employment_id;
    }
    Ok(())
}

async fn appoint(
    tx: &mut impl OrganizationTransaction,
    id: AgentId,
    assignment: Assignment,
) -> Result<Employment> {
    let hire = Employment::new(
        id,
        assignment.department_id,
        assignment.position_id,
        assignment.manager_id,
        Utc::now(),
    )?;
    validate_assignment(tx, &hire).await?;
    Ok(tx.insert_employment(&hire).await?)
}

enum Change {
    Reassign(Assignment),
    Manager(EmploymentId),
    Suspend,
    Resume,
    End,
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn hire(
        &self,
        profile: EmployeeProfile,
        assignment: Assignment,
    ) -> Result<(Agent, Employment)> {
        let (mut tx, _) = self.owner_transaction().await?;
        let now = Utc::now();
        let agent = tx
            .insert_agent(&Agent {
                id: AgentId::generate(),
                name: name(&profile.name)?,
                biography: profile.biography,
                personality: profile.personality,
                version: 1,
                created_at: now,
                updated_at: now,
            })
            .await?;
        let employment = appoint(&mut tx, agent.id, assignment).await?;
        self.record(
            tx,
            "agent.hired",
            "agent",
            agent.id.into_uuid(),
            None,
            json!({"agent":profile_snapshot(&agent),"employment":snapshot(&employment)}),
        )
        .await?;
        Ok((agent, employment))
    }

    pub async fn rehire(&self, id: AgentId, assignment: Assignment) -> Result<Employment> {
        let (mut tx, _) = self.owner_transaction().await?;
        tx.agent(id).await?.ok_or(Error::AgentNotFound)?;
        if tx.current_employment(id).await?.is_some() {
            return Err(StoreError::EmploymentConflict.into());
        }
        let employment = appoint(&mut tx, id, assignment).await?;
        self.record(
            tx,
            "employment.rehired",
            "employment",
            employment.snapshot().id.into_uuid(),
            None,
            snapshot(&employment),
        )
        .await?;
        Ok(employment)
    }

    pub async fn employee(&self, id: AgentId) -> Result<EmployeeDetail> {
        let (mut tx, _) = self.owner_transaction().await?;
        let agent = tx.agent(id).await?.ok_or(Error::AgentNotFound)?;
        let current = tx.current_employment(id).await?;
        self.store.finish(tx).await?;
        Ok(EmployeeDetail { agent, current })
    }

    pub async fn employees(&self, filter: EmploymentFilter, page: Page) -> Result<Vec<Agent>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let employees = tx.agents(filter, page).await?;
        self.store.finish(tx).await?;
        Ok(employees)
    }

    pub async fn employment(&self, id: EmploymentId) -> Result<Employment> {
        let (mut tx, _) = self.owner_transaction().await?;
        let value = tx.employment(id).await?.ok_or(Error::EmploymentNotFound)?;
        self.store.finish(tx).await?;
        Ok(value)
    }

    pub async fn employment_history(
        &self,
        filter: EmploymentFilter,
        page: Page,
    ) -> Result<Vec<Employment>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let history = tx.employment_history(filter, page).await?;
        self.store.finish(tx).await?;
        Ok(history)
    }

    pub async fn update_profile(
        &self,
        id: AgentId,
        version: i32,
        profile: EmployeeProfile,
    ) -> Result<Agent> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut agent = tx.agent(id).await?.ok_or(Error::AgentNotFound)?;
        if version != agent.version {
            return Err(StoreError::StaleVersion.into());
        }
        if tx.current_employment(id).await?.is_none() {
            return Err(Error::NoCurrentEmployment);
        }
        let before = profile_snapshot(&agent);
        agent.name = name(&profile.name)?;
        agent.biography = profile.biography;
        agent.personality = profile.personality;
        let saved = tx.update_agent(&agent).await?;
        self.record(
            tx,
            "agent.updated",
            "agent",
            id.into_uuid(),
            Some(before),
            profile_snapshot(&saved),
        )
        .await?;
        Ok(saved)
    }

    /// 调岗或晋升时传入完整的新任职信息，保留员工 ID、任职 ID 和入职时间。
    pub async fn reassign(
        &self,
        id: EmploymentId,
        version: i32,
        assignment: Assignment,
    ) -> Result<Employment> {
        self.change_employment(id, version, Change::Reassign(assignment))
            .await
    }

    pub async fn set_manager(
        &self,
        id: EmploymentId,
        version: i32,
        manager: EmploymentId,
    ) -> Result<Employment> {
        self.change_employment(id, version, Change::Manager(manager))
            .await
    }

    pub async fn suspend(&self, id: EmploymentId, version: i32) -> Result<Employment> {
        self.change_employment(id, version, Change::Suspend).await
    }

    pub async fn resume(&self, id: EmploymentId, version: i32) -> Result<Employment> {
        self.change_employment(id, version, Change::Resume).await
    }

    pub async fn end_employment(&self, id: EmploymentId, version: i32) -> Result<Employment> {
        self.change_employment(id, version, Change::End).await
    }

    async fn change_employment(
        &self,
        id: EmploymentId,
        version: i32,
        change: Change,
    ) -> Result<Employment> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut item = tx.employment(id).await?.ok_or(Error::EmploymentNotFound)?;
        let old = item.snapshot().clone();
        if old.version != version {
            return Err(StoreError::StaleVersion.into());
        }
        let before = snapshot(&item);
        let action = match change {
            Change::Reassign(a) => {
                item.reassign(a.department_id, a.position_id, a.manager_id)?;
                "employment.reassigned"
            }
            Change::Manager(manager) => {
                item.set_manager(Some(manager))?;
                "employment.manager_changed"
            }
            Change::Suspend => {
                item.suspend()?;
                "employment.suspended"
            }
            Change::Resume => {
                item.resume()?;
                "employment.resumed"
            }
            Change::End => {
                item.end(Utc::now())?;
                "employment.ended"
            }
        };
        if !item.is_active() && tx.has_reports(id).await? {
            return Err(Error::HasReports);
        }
        if !item.is_active() || old.department_id != item.snapshot().department_id {
            let dept = tx
                .department(old.department_id)
                .await?
                .ok_or(Error::DepartmentNotFound)?;
            if dept.leader_employment_id == Some(id) {
                return Err(Error::DepartmentLeader);
            }
        }
        if matches!(
            change,
            Change::Reassign(_) | Change::Manager(_) | Change::Resume
        ) {
            validate_assignment(&mut tx, &item).await?;
        }
        let saved = tx.update_employment(&item).await?;
        self.record(
            tx,
            action,
            "employment",
            id.into_uuid(),
            Some(before),
            snapshot(&saved),
        )
        .await?;
        Ok(saved)
    }
}
