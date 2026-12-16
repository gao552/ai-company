//! 公司、部门、岗位与任职的领域模型。

use chrono::{DateTime, Utc};

use crate::error::DomainError;
use crate::identity::{AgentId, CompanyId, DepartmentId, EmploymentId, HumanId, PositionId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    pub id: AgentId,
    pub name: String,
    pub biography: String,
    pub personality: String,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Company {
    pub id: CompanyId,
    pub owner_id: HumanId,
    pub name: String,
    pub description: String,
    pub status: EntityStatus,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Department {
    pub id: DepartmentId,
    pub parent_id: Option<DepartmentId>,
    pub name: String,
    pub description: String,
    pub leader_employment_id: Option<EmploymentId>,
    pub status: EntityStatus,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Department {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.parent_id == Some(self.id) {
            return Err(DomainError::SelfParent);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    pub id: PositionId,
    pub title: String,
    pub responsibilities: Vec<String>,
    pub status: EntityStatus,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityStatus {
    Active,
    Archived,
}

impl EntityStatus {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmploymentStatus {
    Active,
    Suspended,
    Ended,
}

impl EmploymentStatus {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    /// 是否仍然有效占用“未结束任职”名额。
    pub const fn is_unended(self) -> bool {
        matches!(self, Self::Active | Self::Suspended)
    }

    pub const fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (Self::Active, Self::Suspended)
                | (Self::Active, Self::Ended)
                | (Self::Suspended, Self::Active)
                | (Self::Suspended, Self::Ended)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Employment(EmploymentSnapshot);

/// 持久化快照。版本和更新时间由仓储在写入成功时统一更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmploymentSnapshot {
    pub id: EmploymentId,
    pub agent_id: AgentId,
    pub department_id: DepartmentId,
    pub position_id: PositionId,
    pub manager_employment_id: Option<EmploymentId>,
    pub status: EmploymentStatus,
    pub joined_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl Employment {
    pub fn new(
        agent_id: AgentId,
        department_id: DepartmentId,
        position_id: PositionId,
        manager_employment_id: Option<EmploymentId>,
        joined_at: DateTime<Utc>,
    ) -> Result<Self, DomainError> {
        Self::restore(EmploymentSnapshot {
            id: EmploymentId::generate(),
            agent_id,
            department_id,
            position_id,
            manager_employment_id,
            status: EmploymentStatus::Active,
            joined_at,
            ended_at: None,
            version: 1,
            created_at: joined_at,
            updated_at: joined_at,
        })
    }

    /// 仅用于从持久化记录恢复任职。重新入职使用 new 创建新任职记录。
    pub fn restore(snapshot: EmploymentSnapshot) -> Result<Self, DomainError> {
        let employment = Self(snapshot);
        employment.validate()?;
        Ok(employment)
    }

    pub fn snapshot(&self) -> &EmploymentSnapshot {
        &self.0
    }

    /// 校验仅依赖单条任职即可判断的不变量。
    ///
    /// 跨任职和跨部门的约束（汇报环、负责人有效性、唯一根负责人等）
    /// 由服务层在事务中校验。
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.0.version <= 0 {
            return Err(DomainError::InvalidVersion);
        }
        if self.0.manager_employment_id == Some(self.0.id) {
            return Err(DomainError::SelfManager);
        }

        match (self.0.status, self.0.ended_at) {
            (EmploymentStatus::Ended, None) => Err(DomainError::MissingEndedAt),
            (EmploymentStatus::Ended, Some(ended_at)) if ended_at < self.0.joined_at => {
                Err(DomainError::EndedBeforeJoined)
            }
            (EmploymentStatus::Ended, Some(_)) => Ok(()),
            (EmploymentStatus::Active | EmploymentStatus::Suspended, Some(_)) => {
                Err(DomainError::UnexpectedEndedAt)
            }
            (EmploymentStatus::Active | EmploymentStatus::Suspended, None) => Ok(()),
        }
    }

    pub const fn is_active(&self) -> bool {
        self.0.status.is_active()
    }

    pub const fn is_unended(&self) -> bool {
        self.0.status.is_unended()
    }

    /// 是否为有效且没有直属上级的任职（根负责人候选）。
    pub const fn is_active_root(&self) -> bool {
        self.is_active() && self.0.manager_employment_id.is_none()
    }

    pub fn set_manager(
        &mut self,
        manager_employment_id: Option<EmploymentId>,
    ) -> Result<(), DomainError> {
        if !self.is_unended() {
            return Err(DomainError::EndedEmployment);
        }
        if manager_employment_id == Some(self.0.id) {
            return Err(DomainError::SelfManager);
        }

        self.0.manager_employment_id = manager_employment_id;
        Ok(())
    }

    /// 调岗和晋升沿用同一份任职及入职时间。
    pub fn reassign(
        &mut self,
        department: DepartmentId,
        position: PositionId,
        manager: Option<EmploymentId>,
    ) -> Result<(), DomainError> {
        self.set_manager(manager)?;
        self.0.department_id = department;
        self.0.position_id = position;
        Ok(())
    }

    pub fn suspend(&mut self) -> Result<(), DomainError> {
        self.ensure_transition(EmploymentStatus::Suspended)?;
        self.0.status = EmploymentStatus::Suspended;
        Ok(())
    }

    pub fn resume(&mut self) -> Result<(), DomainError> {
        self.ensure_transition(EmploymentStatus::Active)?;
        self.0.status = EmploymentStatus::Active;
        Ok(())
    }

    pub fn end(&mut self, ended_at: DateTime<Utc>) -> Result<(), DomainError> {
        self.ensure_transition(EmploymentStatus::Ended)?;

        if ended_at < self.0.joined_at {
            return Err(DomainError::EndedBeforeJoined);
        }

        self.0.status = EmploymentStatus::Ended;
        self.0.ended_at = Some(ended_at);
        Ok(())
    }

    fn ensure_transition(&self, next: EmploymentStatus) -> Result<(), DomainError> {
        if self.0.status.can_transition_to(next) {
            Ok(())
        } else {
            Err(DomainError::InvalidEmploymentTransition {
                from: self.0.status,
                to: next,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn time(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, day, 0, 0, 0)
            .single()
            .expect("valid test timestamp")
    }

    fn active_employment() -> Employment {
        Employment::new(
            AgentId::generate(),
            DepartmentId::generate(),
            PositionId::generate(),
            None,
            time(1),
        )
        .unwrap()
    }

    #[test]
    fn department_cannot_be_its_own_parent() {
        let mut department = Department {
            id: DepartmentId::generate(),
            parent_id: None,
            name: "Engineering".into(),
            description: String::new(),
            leader_employment_id: None,
            status: EntityStatus::Active,
            version: 1,
            created_at: time(1),
            updated_at: time(1),
        };
        department.validate().unwrap();
        department.parent_id = Some(department.id);
        assert_eq!(department.validate(), Err(DomainError::SelfParent));
    }

    #[test]
    fn ended_employment_keeps_manager_and_rehire_gets_new_id() {
        let mut old = active_employment();
        old.set_manager(Some(EmploymentId::generate())).unwrap();
        old.end(time(2)).unwrap();
        let saved = old.snapshot().clone();
        let mut restored = Employment::restore(saved.clone()).unwrap();
        assert_eq!(
            restored.set_manager(None),
            Err(DomainError::EndedEmployment)
        );
        assert_eq!(restored.snapshot(), &saved);
        let new = Employment::new(
            saved.agent_id,
            DepartmentId::generate(),
            PositionId::generate(),
            None,
            time(3),
        )
        .unwrap();
        assert_eq!(new.snapshot().agent_id, saved.agent_id);
        assert_ne!(new.snapshot().id, saved.id);
        assert!(new.is_active());
    }

    #[test]
    fn restore_rejects_nonpositive_versions() {
        let mut row = active_employment().snapshot().clone();
        for version in [0, -1] {
            row.version = version;
            assert_eq!(
                Employment::restore(row.clone()),
                Err(DomainError::InvalidVersion)
            );
        }
    }

    #[test]
    fn active_employment_can_be_suspended_and_resumed() {
        let mut employment = active_employment();
        assert!(employment.validate().is_ok());
        assert!(employment.is_active());
        assert!(employment.is_unended());

        employment.suspend().unwrap();
        assert_eq!(employment.snapshot().status, EmploymentStatus::Suspended);
        assert!(!employment.is_active());
        assert!(employment.is_unended());
        employment.validate().unwrap();

        employment.resume().unwrap();
        assert_eq!(employment.snapshot().status, EmploymentStatus::Active);
        assert!(employment.is_active());
    }

    #[test]
    fn active_and_suspended_employments_can_end() {
        let mut active = active_employment();
        active.end(time(10)).unwrap();
        assert_eq!(active.snapshot().status, EmploymentStatus::Ended);
        assert_eq!(active.snapshot().ended_at, Some(time(10)));
        assert!(!active.is_unended());
        active.validate().unwrap();

        let mut suspended = active_employment();
        suspended.suspend().unwrap();
        suspended.end(time(10)).unwrap();
        assert_eq!(suspended.snapshot().status, EmploymentStatus::Ended);
        assert!(!suspended.is_unended());
    }

    #[test]
    fn ended_employment_is_terminal() {
        let mut employment = active_employment();
        employment.end(time(2)).unwrap();

        assert_eq!(
            employment.resume(),
            Err(DomainError::InvalidEmploymentTransition {
                from: EmploymentStatus::Ended,
                to: EmploymentStatus::Active,
            })
        );
        assert_eq!(
            employment.suspend(),
            Err(DomainError::InvalidEmploymentTransition {
                from: EmploymentStatus::Ended,
                to: EmploymentStatus::Suspended,
            })
        );
        assert_eq!(
            employment.end(time(3)),
            Err(DomainError::InvalidEmploymentTransition {
                from: EmploymentStatus::Ended,
                to: EmploymentStatus::Ended,
            })
        );
        assert_eq!(employment.snapshot().status, EmploymentStatus::Ended);
        assert_eq!(employment.snapshot().ended_at, Some(time(2)));
    }

    #[test]
    fn cannot_apply_a_transition_to_the_same_status() {
        let mut employment = active_employment();
        assert!(matches!(
            employment.resume(),
            Err(DomainError::InvalidEmploymentTransition { .. })
        ));

        let mut suspended = active_employment();
        suspended.suspend().unwrap();
        assert!(matches!(
            suspended.suspend(),
            Err(DomainError::InvalidEmploymentTransition { .. })
        ));
    }

    #[test]
    fn employment_cannot_end_before_it_started() {
        let mut employment = active_employment();

        assert_eq!(
            employment.end(time(1) - chrono::Duration::seconds(1)),
            Err(DomainError::EndedBeforeJoined)
        );
        assert_eq!(employment.snapshot().status, EmploymentStatus::Active);
        assert_eq!(employment.snapshot().ended_at, None);
    }

    #[test]
    fn employment_cannot_manage_itself() {
        let mut employment = active_employment();
        let id = employment.snapshot().id;

        assert_eq!(
            employment.set_manager(Some(id)),
            Err(DomainError::SelfManager)
        );
        let mut row = employment.snapshot().clone();
        row.manager_employment_id = Some(id);
        assert_eq!(Employment::restore(row), Err(DomainError::SelfManager));
    }

    #[test]
    fn validate_rejects_inconsistent_timestamps() {
        let mut row = active_employment().snapshot().clone();
        row.ended_at = Some(time(2));
        for status in [EmploymentStatus::Active, EmploymentStatus::Suspended] {
            row.status = status;
            assert_eq!(
                Employment::restore(row.clone()),
                Err(DomainError::UnexpectedEndedAt)
            );
        }
        row.status = EmploymentStatus::Ended;
        row.ended_at = None;
        assert_eq!(
            Employment::restore(row.clone()),
            Err(DomainError::MissingEndedAt)
        );
        row.joined_at = time(2);
        row.ended_at = Some(time(1));
        assert_eq!(
            Employment::restore(row),
            Err(DomainError::EndedBeforeJoined)
        );
    }

    #[test]
    fn active_root_requires_active_status_and_no_manager() {
        let mut employment = active_employment();
        assert!(employment.is_active_root());

        employment
            .set_manager(Some(EmploymentId::generate()))
            .unwrap();
        assert!(!employment.is_active_root());

        let mut suspended = active_employment();
        suspended.suspend().unwrap();
        assert!(suspended.snapshot().manager_employment_id.is_none());
        assert!(!suspended.is_active_root());
    }

    #[test]
    fn status_transition_table_matches_business_rules() {
        use EmploymentStatus::{Active, Ended, Suspended};

        assert!(Active.can_transition_to(Suspended));
        assert!(Active.can_transition_to(Ended));
        assert!(Suspended.can_transition_to(Active));
        assert!(Suspended.can_transition_to(Ended));

        assert!(!Active.can_transition_to(Active));
        assert!(!Suspended.can_transition_to(Suspended));
        assert!(!Ended.can_transition_to(Active));
        assert!(!Ended.can_transition_to(Suspended));
        assert!(!Ended.can_transition_to(Ended));
    }

    #[test]
    fn entity_status_is_active_only_when_active() {
        assert!(EntityStatus::Active.is_active());
        assert!(!EntityStatus::Archived.is_active());
    }
}
