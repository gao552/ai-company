use super::{
    organization::{audits, human},
    with_db,
};
use ai_company_application::{
    organization::{Assignment, EmployeeProfile, OrganizationError as Error, OrganizationService},
    ports::{EmploymentFilter, Page, StoreError},
};
use ai_company_domain::{EmploymentId, EmploymentStatus};
use ai_company_persistence::Database;
use tokio::sync::Barrier;

const PAGE: Page = Page {
    offset: 0,
    limit: 20,
};
pub(super) fn profile(name: &str) -> EmployeeProfile {
    EmployeeProfile {
        name: name.into(),
        biography: "开发经验".into(),
        personality: "认真".into(),
    }
}

pub(super) async fn setup(
    db: &Database,
) -> (OrganizationService<'_, Database>, Assignment, EmploymentId) {
    let service = OrganizationService::new(db, human(db).await);
    let (_, root) = service.initialize("公司", "", "总部").await.unwrap();
    let position = service.create_position("经理", vec![]).await.unwrap();
    let job = Assignment {
        department_id: root.id,
        position_id: position.id,
        manager_id: None,
    };
    let (_, boss) = service.hire(profile("林"), job).await.unwrap();
    (service, job, boss.snapshot().id)
}

#[tokio::test]
async fn lifecycle_preserves_identity_and_audit_history() {
    async fn check(db: &Database) {
        let (svc, root, boss) = setup(db).await;
        let department = svc
            .create_department(root.department_id, "研发", "")
            .await
            .unwrap();
        let role = svc.create_position("研发人员", vec![]).await.unwrap();
        let job = Assignment {
            department_id: department.id,
            position_id: role.id,
            manager_id: Some(boss),
        };
        let before = audits(db).await;
        let (agent, first) = svc.hire(profile("林"), job).await.unwrap();
        let id = first.snapshot().id;
        let mut edited = profile("陈");
        edited.biography = "项目管理".into();
        edited.personality = "冷静".into();
        let updated = svc.update_profile(agent.id, 1, edited).await.unwrap();
        assert_eq!(updated.id, agent.id);
        assert_eq!(updated.version, 2);
        assert!(matches!(
            svc.update_profile(agent.id, 1, profile("过期")).await,
            Err(Error::Store(StoreError::StaleVersion))
        ));
        let promoted = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let moved = svc.reassign(id, 1, promoted).await.unwrap();
        assert_eq!(moved.snapshot().joined_at, first.snapshot().joined_at);
        assert_eq!(moved.snapshot().id, id);
        assert_eq!(moved.snapshot().position_id, root.position_id);
        assert!(matches!(
            svc.suspend(id, 1).await,
            Err(Error::Store(StoreError::StaleVersion))
        ));
        let stopped = svc.suspend(id, 2).await.unwrap();
        assert!(!stopped.is_active());
        assert!(matches!(
            svc.rehire(agent.id, job).await,
            Err(Error::Store(StoreError::EmploymentConflict))
        ));
        let filter = EmploymentFilter {
            agent_id: Some(agent.id),
            status: Some(EmploymentStatus::Suspended),
            ..Default::default()
        };
        assert_eq!(
            svc.employees(filter, PAGE).await.unwrap(),
            vec![updated.clone()]
        );
        let resumed = svc.resume(id, 3).await.unwrap();
        assert!(resumed.is_active());
        let ended = svc.end_employment(id, 4).await.unwrap();
        assert!(ended.snapshot().ended_at.is_some());
        assert!(svc.employee(agent.id).await.unwrap().current.is_none());
        assert!(matches!(
            svc.update_profile(agent.id, 2, profile("离职")).await,
            Err(Error::NoCurrentEmployment)
        ));
        assert!(matches!(
            svc.resume(id, 5).await,
            Err(Error::InvalidEmployment(_))
        ));
        assert!(matches!(
            svc.reassign(id, 5, job).await,
            Err(Error::InvalidEmployment(_))
        ));
        assert_eq!(audits(db).await, before + 6);
        let gate = Barrier::new(2);
        let rehire = async || {
            gate.wait().await;
            svc.rehire(agent.id, job).await
        };
        let new = match tokio::join!(rehire(), rehire()) {
            (Ok(new), Err(Error::Store(StoreError::EmploymentConflict)))
            | (Err(Error::Store(StoreError::EmploymentConflict)), Ok(new)) => new,
            other => panic!("unexpected rehire: {other:?}"),
        };
        assert_ne!(new.snapshot().id, id);
        let detail = svc.employee(agent.id).await.unwrap();
        assert_eq!(detail.agent, updated);
        assert_eq!(detail.current, Some(new.clone()));
        assert_eq!(audits(db).await, before + 7);
        let all = EmploymentFilter {
            agent_id: Some(agent.id),
            ..Default::default()
        };
        assert_eq!(
            svc.employment_history(all, PAGE).await.unwrap(),
            vec![new, ended.clone()]
        );
        assert_eq!(
            svc.employment_history(
                all,
                Page {
                    offset: 1,
                    limit: 1
                }
            )
            .await
            .unwrap(),
            vec![ended]
        );
        let old = EmploymentFilter {
            status: Some(EmploymentStatus::Ended),
            ..all
        };
        assert!(svc.employees(old, PAGE).await.unwrap().is_empty());
        assert_eq!(svc.employment_history(old, PAGE).await.unwrap().len(), 1);
        let active = EmploymentFilter {
            department_id: Some(department.id),
            position_id: Some(role.id),
            status: Some(EmploymentStatus::Active),
            ..all
        };
        assert_eq!(svc.employees(active, PAGE).await.unwrap(), vec![updated]);
        let recorded: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM audit_records
             WHERE action='employment.reassigned' AND target_id=$1 AND before->>'department_id'=$2
             AND after->>'department_id'=$3 AND before->>'agent_id'=after->>'agent_id')",
        )
        .bind(id.into_uuid())
        .bind(department.id.to_string())
        .bind(root.department_id.to_string())
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert!(recorded);
    }
    with_db(check).await;
}

#[tokio::test]
async fn invalid_hires_and_relationship_changes_leave_no_partial_data() {
    async fn check(db: &Database) {
        let (svc, root, boss) = setup(db).await;
        let dept = svc
            .create_department(root.department_id, "研发", "")
            .await
            .unwrap();
        let job = Assignment {
            department_id: dept.id,
            manager_id: Some(boss),
            ..root
        };
        let (_, staff) = svc.hire(profile("员工"), job).await.unwrap();
        let staff_id = staff.snapshot().id;
        let sub = Assignment {
            manager_id: Some(staff_id),
            ..job
        };
        let (_, junior) = svc.hire(profile("助理"), sub).await.unwrap();
        let junior_id = junior.snapshot().id;
        let cycle = Assignment {
            manager_id: Some(junior_id),
            ..job
        };
        assert!(matches!(
            svc.reassign(staff_id, 1, cycle).await,
            Err(Error::ReportingCycle)
        ));
        assert!(matches!(
            svc.end_employment(boss, 1).await,
            Err(Error::HasReports)
        ));
        assert!(matches!(
            svc.suspend(staff_id, 1).await,
            Err(Error::HasReports)
        ));
        svc.suspend(junior_id, 1).await.unwrap();
        assert!(matches!(
            svc.end_employment(staff_id, 1).await,
            Err(Error::HasReports)
        ));
        assert!(matches!(
            svc.hire(profile("无效上级"), cycle).await,
            Err(Error::InactiveManager)
        ));
        svc.end_employment(junior_id, 2).await.unwrap();
        sqlx::query("UPDATE departments SET leader_employment_id=$1 WHERE id=$2")
            .bind(staff_id.into_uuid())
            .bind(dept.id.into_uuid())
            .execute(db.pool())
            .await
            .unwrap();
        assert!(matches!(
            svc.suspend(staff_id, 1).await,
            Err(Error::DepartmentLeader)
        ));
        assert!(matches!(
            svc.reassign(
                staff_id,
                1,
                Assignment {
                    manager_id: Some(boss),
                    ..root
                }
            )
            .await,
            Err(Error::DepartmentLeader)
        ));
        let inactive = svc
            .create_department(root.department_id, "旧部门", "")
            .await
            .unwrap();
        svc.archive_department(inactive.id, 1).await.unwrap();
        let retired = svc.create_position("旧岗位", vec![]).await.unwrap();
        svc.archive_position(retired.id, 1).await.unwrap();
        let before = audits(db).await;
        for invalid in [
            Assignment {
                department_id: inactive.id,
                ..job
            },
            Assignment {
                position_id: retired.id,
                ..job
            },
        ] {
            assert!(matches!(
                svc.hire(profile("失败"), invalid).await,
                Err(Error::Archived)
            ));
        }
        assert!(matches!(
            svc.hire(profile("第二位"), root).await,
            Err(Error::Store(StoreError::RootLeaderConflict))
        ));
        assert!(matches!(
            svc.hire(profile("无效上级"), cycle).await,
            Err(Error::InactiveManager)
        ));
        let outsider = OrganizationService::new(db, human(db).await);
        assert!(matches!(
            outsider.hire(profile("越权"), job).await,
            Err(Error::Forbidden)
        ));
        assert_eq!(
            svc.employees(Default::default(), PAGE).await.unwrap().len(),
            3
        );
        assert_eq!(audits(db).await, before);
    }
    with_db(check).await;
}
