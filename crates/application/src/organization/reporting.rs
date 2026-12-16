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
    pub async fn root_leader(&self) -> Result<Option<EmploymentId>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let root = tx.active_root().await?;
        tx.commit().await?;
        Ok(root)
    }

    pub async fn direct_manager(&self, id: EmploymentId) -> Result<Option<EmploymentId>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let manager = current(&mut tx, id).await?.snapshot().manager_employment_id;
        tx.commit().await?;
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
        tx.commit().await?;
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
        tx.commit().await?;
        Ok(reports)
    }
}
