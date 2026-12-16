use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::organization::{Assignment, OrganizationError as Error};
use ai_company_persistence::Database;

#[tokio::test]
async fn query_and_change_manager() {
    async fn check(db: &Database) {
        let (svc, job, root) = setup(db).await;
        let (_, mid) = svc
            .hire(
                profile("主管"),
                Assignment {
                    manager_id: Some(root),
                    ..job
                },
            )
            .await
            .unwrap();
        let m = mid.snapshot().id;
        let (_, worker) = svc
            .hire(
                profile("员工"),
                Assignment {
                    manager_id: Some(m),
                    ..job
                },
            )
            .await
            .unwrap();
        let w = worker.snapshot().id;
        assert_eq!(svc.root_leader().await.unwrap(), Some(root));
        assert_eq!(svc.direct_manager(root).await.unwrap(), None);
        assert_eq!(svc.direct_reports(m).await.unwrap(), vec![worker]);
        let chain = svc.reporting_chain(w).await.unwrap();
        assert_eq!(
            chain.iter().map(|e| e.snapshot().id).collect::<Vec<_>>(),
            [m, root]
        );
        assert!(matches!(
            svc.set_manager(m, 1, w).await,
            Err(Error::ReportingCycle)
        ));
        svc.set_manager(w, 1, root).await.unwrap();
        assert_eq!(svc.direct_manager(w).await.unwrap(), Some(root));
        assert!(svc.direct_reports(m).await.unwrap().is_empty());
    }
    with_db(check).await;
}

#[tokio::test]
async fn department_leader_must_be_an_active_member() {
    async fn check(db: &Database) {
        let (svc, job, root) = setup(db).await;
        let d = svc
            .create_department(job.department_id, "设计", "")
            .await
            .unwrap();
        let post = Assignment {
            department_id: d.id,
            manager_id: Some(root),
            ..job
        };
        let (_, a) = svc.hire(profile("甲"), post).await.unwrap();
        let (_, b) = svc.hire(profile("乙"), post).await.unwrap();
        let a = a.snapshot().id;
        let b = b.snapshot().id;
        assert!(matches!(
            svc.set_department_leader(d.id, 1, Some(root)).await,
            Err(Error::InvalidDepartmentLeader)
        ));
        svc.set_department_leader(d.id, 1, Some(a)).await.unwrap();
        assert!(matches!(
            svc.suspend(a, 1).await,
            Err(Error::DepartmentLeader)
        ));
        svc.set_department_leader(d.id, 2, Some(b)).await.unwrap();
        assert_eq!(svc.department_leader(d.id).await.unwrap(), Some(b));
        assert_eq!(svc.direct_manager(a).await.unwrap(), Some(root));
        svc.suspend(a, 1).await.unwrap();
        assert!(matches!(
            svc.set_department_leader(d.id, 3, Some(a)).await,
            Err(Error::InvalidDepartmentLeader)
        ));
        svc.end_employment(a, 2).await.unwrap();
        assert!(matches!(
            svc.set_department_leader(d.id, 3, Some(a)).await,
            Err(Error::InvalidDepartmentLeader)
        ));
        svc.set_department_leader(d.id, 3, None).await.unwrap();
        assert_eq!(svc.department_leader(d.id).await.unwrap(), None);
    }
    with_db(check).await;
}

#[tokio::test]
async fn disconnected_cycle_is_detected() {
    async fn check(db: &Database) {
        let (svc, job, root) = setup(db).await;
        let (_, a) = svc
            .hire(
                profile("甲"),
                Assignment {
                    manager_id: Some(root),
                    ..job
                },
            )
            .await
            .unwrap();
        let (_, b) = svc
            .hire(
                profile("乙"),
                Assignment {
                    manager_id: Some(a.snapshot().id),
                    ..job
                },
            )
            .await
            .unwrap();
        svc.validate_reporting().await.unwrap();
        // 模拟绕过应用层写入的孤立环，根负责人仍存在。
        sqlx::query("UPDATE employments SET manager_employment_id=$1 WHERE id=$2")
            .bind(b.snapshot().id.into_uuid())
            .bind(a.snapshot().id.into_uuid())
            .execute(db.pool())
            .await
            .unwrap();
        assert!(matches!(
            svc.validate_reporting().await,
            Err(Error::ReportingCycle)
        ));
    }
    with_db(check).await;
}

#[tokio::test]
async fn batch_uses_final_graph_and_rolls_back_all_changes() {
    use ai_company_application::organization::ManagerChange;
    async fn check(db: &Database) {
        let (svc, job, root) = setup(db).await;
        let (_, a) = svc
            .hire(
                profile("甲"),
                Assignment {
                    manager_id: Some(root),
                    ..job
                },
            )
            .await
            .unwrap();
        let a = a.snapshot().id;
        let (_, b) = svc
            .hire(
                profile("乙"),
                Assignment {
                    manager_id: Some(a),
                    ..job
                },
            )
            .await
            .unwrap();
        let b = b.snapshot().id;
        let first = ManagerChange {
            employee: a,
            version: 1,
            manager: b,
        };
        let second = ManagerChange {
            employee: b,
            version: 1,
            manager: root,
        };
        let count = super::organization::audits(db).await;
        assert!(matches!(
            svc.reassign_reports(&[first]).await,
            Err(Error::ReportingCycle)
        ));
        assert!(svc
            .reassign_reports(&[
                first,
                ManagerChange {
                    version: 2,
                    ..second
                }
            ])
            .await
            .is_err());
        assert_eq!(svc.direct_manager(a).await.unwrap(), Some(root));
        assert_eq!(super::organization::audits(db).await, count);
        svc.reassign_reports(&[first, second]).await.unwrap();
        assert_eq!(svc.direct_manager(a).await.unwrap(), Some(b));
        assert_eq!(svc.direct_manager(b).await.unwrap(), Some(root));
        assert_eq!(super::organization::audits(db).await, count + 1);
    }
    with_db(check).await;
}
