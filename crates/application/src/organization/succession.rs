use super::{
    departments, employees::snapshot, reporting::validate_graph, Assignment,
    OrganizationError as Error, OrganizationService, Result,
};
use crate::ports::{OrganizationStore, OrganizationTransaction, StoreError};
use ai_company_domain::{Employment, EmploymentId, PositionId};
use chrono::Utc;
use serde_json::json;

#[derive(Debug, Clone, Copy)]
pub enum Departure {
    End,
    Suspend,
    Transfer(Assignment),
}

#[derive(Debug, Clone, Copy)]
pub struct Succession {
    pub outgoing: EmploymentId,
    pub outgoing_version: i32,
    pub successor: EmploymentId,
    pub successor_version: i32,
    /// 不指定时保留继任者原岗位。
    pub successor_position: Option<PositionId>,
    /// 原任职兼任部门负责人时，必须提供对应部门的当前版本。
    pub department_version: Option<i32>,
    pub departure: Departure,
}

async fn active(
    tx: &mut impl OrganizationTransaction,
    id: EmploymentId,
    version: i32,
) -> Result<Employment> {
    let item = tx.employment(id).await?.ok_or(Error::EmploymentNotFound)?;
    if item.snapshot().version != version {
        return Err(StoreError::StaleVersion.into());
    }
    if !item.is_active() {
        return Err(Error::InactiveManager);
    }
    Ok(item)
}

async fn available(tx: &mut impl OrganizationTransaction, job: &Employment) -> Result<()> {
    let s = job.snapshot();
    let d = tx
        .department(s.department_id)
        .await?
        .ok_or(Error::DepartmentNotFound)?;
    let p = tx
        .position(s.position_id)
        .await?
        .ok_or(Error::PositionNotFound)?;
    if !d.status.is_active() || !p.status.is_active() {
        return Err(Error::Archived);
    }
    Ok(())
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    /// 交接当前所有未结束的直属下属。所有写入和一条汇总审计在同一公司锁内完成。
    pub async fn handover(&self, plan: Succession) -> Result<Employment> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut old = active(&mut tx, plan.outgoing, plan.outgoing_version).await?;
        let changing_root = old.is_active_root();
        if plan.outgoing == plan.successor {
            return Err(Error::InvalidSuccessor);
        }
        let mut next = active(&mut tx, plan.successor, plan.successor_version).await?;
        if next.is_active_root() {
            return Err(Error::InvalidSuccessor);
        }
        let dept_id = old.snapshot().department_id;
        let mut dept = tx
            .department(dept_id)
            .await?
            .ok_or(Error::DepartmentNotFound)?;
        let replace = dept.leader_employment_id == Some(plan.outgoing);
        if plan.department_version != replace.then_some(dept.version) {
            return Err(StoreError::StaleVersion.into());
        }
        if next.snapshot().department_id != dept_id {
            let source = tx
                .department(next.snapshot().department_id)
                .await?
                .ok_or(Error::DepartmentNotFound)?;
            if source.leader_employment_id == Some(plan.successor) {
                return Err(Error::DepartmentLeader);
            }
        }
        let mut before = vec![snapshot(&old), snapshot(&next)];
        let dept_before = replace.then(|| departments::snapshot(&dept));
        let position = plan
            .successor_position
            .unwrap_or(next.snapshot().position_id);
        next.reassign(dept_id, position, old.snapshot().manager_employment_id)?;
        available(&mut tx, &next).await?;
        match plan.departure {
            Departure::End => old.end(Utc::now())?,
            Departure::Suspend => old.suspend()?,
            Departure::Transfer(a) => {
                if a.manager_id.is_none() {
                    return Err(Error::InvalidRootLeader);
                }
                old.reassign(a.department_id, a.position_id, a.manager_id)?;
                available(&mut tx, &old).await?;
            }
        }
        let reports = tx.unended_employments().await?;
        // 根负责人部分唯一索引立即生效，先释放旧根。跨部门调出前还需释放负责人外键。
        let former = if changing_root {
            if replace && old.snapshot().department_id != dept_id {
                dept.leader_employment_id = None;
                dept = tx.update_department(&dept).await?;
            }
            Some(tx.update_employment(&old).await?)
        } else {
            None
        };
        let saved = tx.update_employment(&next).await?;
        if replace {
            dept.leader_employment_id = Some(plan.successor);
            dept = tx.update_department(&dept).await?;
        }
        let former = match former {
            Some(saved) => saved,
            None => tx.update_employment(&old).await?,
        };
        let mut after = vec![snapshot(&former), snapshot(&saved)];
        for mut report in reports {
            let row = report.snapshot();
            if row.manager_employment_id != Some(plan.outgoing) || row.id == plan.successor {
                continue;
            }
            before.push(snapshot(&report));
            report.set_manager(Some(plan.successor))?;
            after.push(snapshot(&tx.update_employment(&report).await?));
        }
        validate_graph(&mut tx).await?;
        self.record(
            tx,
            "employment.handover",
            "employment",
            plan.outgoing.into_uuid(),
            Some(json!({"employments":before,"department":dept_before})),
            json!({"employments":after,"department":replace.then(||departments::snapshot(&dept))}),
        )
        .await?;
        Ok(saved)
    }
}
