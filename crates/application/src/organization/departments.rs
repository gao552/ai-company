use super::{editable, name, OrganizationError, OrganizationService, Result};
use crate::ports::{OrganizationStore, OrganizationTransaction};
use ai_company_domain::{Department, DepartmentId, EmploymentId, EntityStatus};
use chrono::Utc;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug)]
pub struct DepartmentNode {
    pub department: Department,
    pub children: Vec<DepartmentNode>,
}

pub(super) fn new_department(
    parent_id: Option<DepartmentId>,
    title: &str,
    description: &str,
) -> Result<Department> {
    let now = Utc::now();
    Ok(Department {
        id: DepartmentId::generate(),
        parent_id,
        name: name(title)?,
        description: description.into(),
        leader_employment_id: None,
        status: EntityStatus::Active,
        version: 1,
        created_at: now,
        updated_at: now,
    })
}

pub(super) fn snapshot(d: &Department) -> Value {
    json!({"id":d.id.to_string(),"name":d.name,"description":d.description,
        "parent_id":d.parent_id.map(|id|id.to_string()),"leader_employment_id":d.leader_employment_id.map(|id|id.to_string()),
        "status":if d.status.is_active(){"active"}else{"archived"},"version":d.version})
}

async fn get(tx: &mut impl OrganizationTransaction, id: DepartmentId) -> Result<Department> {
    tx.department(id)
        .await?
        .ok_or(OrganizationError::DepartmentNotFound)
}

fn subtree(
    department: Department,
    children: &mut HashMap<DepartmentId, Vec<Department>>,
) -> DepartmentNode {
    let nodes = children
        .remove(&department.id)
        .unwrap_or_default()
        .into_iter()
        .map(|child| subtree(child, children))
        .collect();
    DepartmentNode {
        department,
        children: nodes,
    }
}

impl<S: OrganizationStore> OrganizationService<'_, S> {
    pub async fn department_leader(&self, id: DepartmentId) -> Result<Option<EmploymentId>> {
        Ok(self.department(id).await?.leader_employment_id)
    }

    pub async fn set_department_leader(
        &self,
        id: DepartmentId,
        version: i32,
        leader: Option<EmploymentId>,
    ) -> Result<Department> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut dept = get(&mut tx, id).await?;
        editable(dept.status, dept.version, version)?;
        if let Some(next) = leader {
            let employment = tx
                .employment(next)
                .await?
                .ok_or(OrganizationError::EmploymentNotFound)?;
            if !employment.is_active() || employment.snapshot().department_id != id {
                return Err(OrganizationError::InvalidDepartmentLeader);
            }
        }
        let before = snapshot(&dept);
        dept.leader_employment_id = leader;
        let saved = tx.update_department(&dept).await?;
        self.record(
            tx,
            "department.leader_changed",
            "department",
            id.into_uuid(),
            Some(before),
            snapshot(&saved),
        )
        .await?;
        Ok(saved)
    }

    pub async fn department(&self, id: DepartmentId) -> Result<Department> {
        let (mut tx, _) = self.owner_transaction().await?;
        let item = get(&mut tx, id).await?;
        self.store.finish(tx).await?;
        Ok(item)
    }

    /// 包含归档部门，保留历史查询入口。
    pub async fn departments(&self) -> Result<Vec<Department>> {
        let (mut tx, _) = self.owner_transaction().await?;
        let all = tx.departments().await?;
        self.store.finish(tx).await?;
        Ok(all)
    }

    /// 当前组织树只展示未归档部门。
    pub async fn department_tree(&self) -> Result<DepartmentNode> {
        let mut children: HashMap<DepartmentId, Vec<Department>> = HashMap::new();
        let mut root = None;
        for item in self
            .departments()
            .await?
            .into_iter()
            .filter(|d| d.status.is_active())
        {
            match item.parent_id {
                Some(parent) => children.entry(parent).or_default().push(item),
                None => root = Some(item),
            }
        }
        let tree = subtree(root.ok_or(OrganizationError::InvalidRoot)?, &mut children);
        if !children.is_empty() {
            return Err(OrganizationError::DepartmentCycle);
        }
        Ok(tree)
    }

    pub async fn create_department(
        &self,
        parent: DepartmentId,
        title: &str,
        description: &str,
    ) -> Result<Department> {
        let (mut tx, _) = self.owner_transaction().await?;
        if !get(&mut tx, parent).await?.status.is_active() {
            return Err(OrganizationError::Archived);
        }
        let item = tx
            .insert_department(&new_department(Some(parent), title, description)?)
            .await?;
        self.record(
            tx,
            "department.created",
            "department",
            item.id.into_uuid(),
            None,
            snapshot(&item),
        )
        .await?;
        Ok(item)
    }

    /// parent_id 为更新后的父部门，只有原根部门可以传 None。
    pub async fn update_department(
        &self,
        id: DepartmentId,
        version: i32,
        title: &str,
        description: &str,
        parent_id: Option<DepartmentId>,
    ) -> Result<Department> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut item = get(&mut tx, id).await?;
        editable(item.status, item.version, version)?;
        if parent_id.is_none() != item.parent_id.is_none() {
            return Err(OrganizationError::InvalidRoot);
        }
        if parent_id != item.parent_id {
            let all: HashMap<_, _> = tx
                .departments()
                .await?
                .into_iter()
                .map(|d| (d.id, d))
                .collect();
            let mut ancestor = parent_id;
            // 父链至多经过全部部门一次。超出这个上限说明原数据已成环。
            for _ in 0..all.len() {
                let Some(current) = ancestor else { break };
                if current == id {
                    return Err(OrganizationError::DepartmentCycle);
                }
                let parent = all
                    .get(&current)
                    .ok_or(OrganizationError::DepartmentNotFound)?;
                if !parent.status.is_active() {
                    return Err(OrganizationError::Archived);
                }
                ancestor = parent.parent_id;
            }
            if ancestor.is_some() {
                return Err(OrganizationError::DepartmentCycle);
            }
        }
        let before = snapshot(&item);
        item.name = name(title)?;
        item.description = description.into();
        item.parent_id = parent_id;
        let saved = tx.update_department(&item).await?;
        self.record(
            tx,
            "department.updated",
            "department",
            id.into_uuid(),
            Some(before),
            snapshot(&saved),
        )
        .await?;
        Ok(saved)
    }

    pub async fn archive_department(&self, id: DepartmentId, version: i32) -> Result<Department> {
        let (mut tx, _) = self.owner_transaction().await?;
        let mut item = get(&mut tx, id).await?;
        editable(item.status, item.version, version)?;
        if item.parent_id.is_none() || tx.department_in_use(id).await? {
            return Err(OrganizationError::ArchiveBlocked);
        }
        let before = snapshot(&item);
        item.status = EntityStatus::Archived;
        let saved = tx.update_department(&item).await?;
        self.record(
            tx,
            "department.archived",
            "department",
            id.into_uuid(),
            Some(before),
            snapshot(&saved),
        )
        .await?;
        Ok(saved)
    }
}
