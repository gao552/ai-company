use super::{OrganizationError as Error, OrganizationService, Result};
use crate::ports::{OrganizationStore, OrganizationTransaction};
use ai_company_domain::{Employment, EmploymentId};
use std::collections::HashSet;

async fn current(tx: &mut impl OrganizationTransaction, id: EmploymentId) -> Result<Employment> {
    tx.employment(id)
        .await?
        .filter(Employment::is_unended)
        .ok_or(Error::EmploymentNotFound)
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn overview(
        &self,
    ) -> Result<(ai_company_domain::Company, crate::ports::OrganizationCounts)> {
        let (mut tx, company) = self.owner_transaction().await?;
        let counts = tx.counts().await?;
        self.store.finish(tx).await?;
        Ok((company, counts))
    }
    pub async fn current_agents(&self) -> Result<Vec<ai_company_domain::Agent>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let agents = tx.current_agents().await?;
        self.store.finish(tx).await?;
        Ok(agents)
    }

    pub async fn current_employments(&self) -> Result<Vec<Employment>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let rows = tx.unended_employments().await?;
        self.store.finish(tx).await?;
        Ok(rows)
    }

    pub async fn root_leader(&self) -> Result<Option<EmploymentId>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let root = tx.active_root().await?;
        self.store.finish(tx).await?;
        Ok(root)
    }

    pub async fn direct_manager(&self, id: EmploymentId) -> Result<Option<EmploymentId>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let manager = current(&mut tx, id).await?.snapshot().manager_employment_id;
        self.store.finish(tx).await?;
        Ok(manager)
    }

    /// 从直属上级到根负责人，不含自己。
    pub async fn reporting_chain(&self, id: EmploymentId) -> Result<Vec<Employment>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut next = current(&mut tx, id).await?.snapshot().manager_employment_id;
        let mut seen = HashSet::from([id]);
        let mut chain = Vec::new();
        while let Some(manager) = next {
            if !seen.insert(manager) {
                return Err(Error::ReportingCycle);
            }
            let item = current(&mut tx, manager).await?;
            if !item.is_active() {
                return Err(Error::InactiveManager);
            }
            next = item.snapshot().manager_employment_id;
            chain.push(item);
        }
        self.store.finish(tx).await?;
        Ok(chain)
    }

    /// 停用的下属仍保留汇报关系，离职记录仅在任职历史中查询。
    pub async fn direct_reports(&self, id: EmploymentId) -> Result<Vec<Employment>> {
        let (mut tx, _) = self.owner_transaction().await?;
        current(&mut tx, id).await?;
        let reports = tx
            .unended_employments()
            .await?
            .into_iter()
            .filter(|e| e.snapshot().manager_employment_id == Some(id))
            .collect();
        self.store.finish(tx).await?;
        Ok(reports)
    }
}

/// 校验锁内的最终组织状态。已确认通向根的路径无需重复遍历。
pub(super) async fn validate_graph(tx: &mut impl OrganizationTransaction) -> Result<()> {
    let rows = tx.unended_employments().await?;
    let by_id: std::collections::HashMap<_, _> =
        rows.iter().map(|e| (e.snapshot().id, e)).collect();
    let departments = tx.departments().await?;
    let mut connected = HashSet::new();
    for dept in &departments {
        if let Some(leader) = dept.leader_employment_id {
            if !dept.status.is_active()
                || !by_id
                    .get(&leader)
                    .is_some_and(|e| e.is_active() && e.snapshot().department_id == dept.id)
            {
                return Err(Error::InvalidDepartmentLeader);
            }
        }
    }
    for root in rows.iter().filter(|e| e.is_active_root()) {
        if !connected.is_empty() {
            return Err(crate::ports::StoreError::RootLeaderConflict.into());
        }
        if !departments.iter().any(|d| {
            d.id == root.snapshot().department_id && d.parent_id.is_none() && d.status.is_active()
        }) {
            return Err(Error::InvalidRootLeader);
        }
        connected.insert(root.snapshot().id);
    }
    for item in &rows {
        if !item.is_active() && item.snapshot().manager_employment_id.is_none() {
            continue;
        }
        let mut path = HashSet::new();
        let mut current = item.snapshot();
        while !connected.contains(&current.id) {
            if !path.insert(current.id) {
                return Err(Error::ReportingCycle);
            }
            let manager = current
                .manager_employment_id
                .ok_or(Error::InvalidRootLeader)?;
            current = by_id
                .get(&manager)
                .filter(|e| e.is_active())
                .ok_or(Error::InactiveManager)?
                .snapshot();
        }
        connected.extend(path);
    }
    Ok(())
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn validate_reporting(&self) -> Result<()> {
        let (mut tx, _) = self.owner_transaction().await?;
        validate_graph(&mut tx).await?;
        self.store.finish(tx).await?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ManagerChange {
    pub employee: EmploymentId,
    pub version: i32,
    pub manager: EmploymentId,
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    /// 所有变更按同一事务的最终状态校验，允许批次中交换上下级。
    pub async fn reassign_reports(&self, changes: &[ManagerChange]) -> Result<Vec<Employment>> {
        if changes.is_empty() {
            return Err(Error::InvalidBatch);
        }
        let (mut tx, self_company) = self.owner_transaction().await?;
        let mut seen = HashSet::new();
        let mut before = Vec::new();
        let mut saved = Vec::new();
        for change in changes {
            if !seen.insert(change.employee) {
                return Err(Error::InvalidBatch);
            }
            let mut item = current(&mut tx, change.employee).await?;
            if item.snapshot().version != change.version {
                return Err(crate::ports::StoreError::StaleVersion.into());
            }
            before.push(super::employees::snapshot(&item));
            item.set_manager(Some(change.manager))?;
            saved.push(tx.update_employment(&item).await?);
        }
        validate_graph(&mut tx).await?;
        let after: Vec<_> = saved.iter().map(super::employees::snapshot).collect();
        self.record(
            tx,
            "company.reports_reassigned",
            "company",
            self_company.id.into_uuid(),
            Some(serde_json::Value::Array(before)),
            serde_json::Value::Array(after),
        )
        .await?;
        Ok(saved)
    }
}
