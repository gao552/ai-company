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

use ai_company_application::organization::{Departure, Succession};

#[tokio::test]
async fn handover_replaces_leader_and_reassigns_suspended_reports() {
    async fn check(db: &Database) {
        let (svc, job, root) = setup(db).await;
        let dept = svc
            .create_department(job.department_id, "技术部", "")
            .await
            .unwrap();
        let (_, head) = svc
            .hire(
                profile("主管"),
                Assignment {
                    department_id: dept.id,
                    manager_id: Some(root),
                    ..job
                },
            )
            .await
            .unwrap();
        let outgoing = head.snapshot().id;
        svc.set_department_leader(dept.id, 1, Some(outgoing))
            .await
            .unwrap();
        let post = Assignment {
            department_id: dept.id,
            manager_id: Some(outgoing),
            ..job
        };
        let (_, next) = svc.hire(profile("接任"), post).await.unwrap();
        let successor = next.snapshot().id;
        let (_, worker) = svc.hire(profile("员工"), post).await.unwrap();
        let w = worker.snapshot().id;
        svc.suspend(w, 1).await.unwrap();
        let role = svc.create_position("技术主管", vec![]).await.unwrap();
        let plan = Succession {
            outgoing,
            outgoing_version: 1,
            successor,
            successor_version: 1,
            successor_position: Some(role.id),
            department_version: Some(2),
            departure: Departure::End,
        };
        let count = super::organization::audits(db).await;
        assert!(svc
            .handover(Succession {
                department_version: Some(1),
                ..plan
            })
            .await
            .is_err());
        let saved = svc.handover(plan).await.unwrap();
        assert_eq!(saved.snapshot().position_id, role.id);
        assert_eq!(svc.direct_manager(successor).await.unwrap(), Some(root));
        assert_eq!(svc.direct_manager(w).await.unwrap(), Some(successor));
        assert_eq!(
            svc.department_leader(dept.id).await.unwrap(),
            Some(successor)
        );
        assert!(svc
            .employee(head.snapshot().agent_id)
            .await
            .unwrap()
            .current
            .is_none());
        assert_eq!(super::organization::audits(db).await, count + 1);
        svc.resume(w, 3).await.unwrap();
        svc.handover(Succession {
            outgoing: successor,
            outgoing_version: 2,
            successor: w,
            successor_version: 4,
            successor_position: None,
            department_version: Some(3),
            departure: Departure::Suspend,
        })
        .await
        .unwrap();
        assert_eq!(svc.department_leader(dept.id).await.unwrap(), Some(w));
        assert!(!svc
            .employee(next.snapshot().agent_id)
            .await
            .unwrap()
            .current
            .unwrap()
            .is_active());
    }
    with_db(check).await;
}
#[tokio::test]
async fn replace_root_and_keep_one_connected_tree() {
    async fn check(db: &Database) {
        let (svc, job, root) = setup(db).await;
        let child = svc
            .create_department(job.department_id, "分部", "")
            .await
            .unwrap();
        let post = Assignment {
            department_id: child.id,
            manager_id: Some(root),
            ..job
        };
        let (_, a) = svc.hire(profile("甲"), post).await.unwrap();
        let (_, b) = svc.hire(profile("乙"), post).await.unwrap();
        let a = a.snapshot().id;
        let b = b.snapshot().id;
        svc.set_department_leader(job.department_id, 1, Some(root))
            .await
            .unwrap();
        let mut plan = Succession {
            outgoing: root,
            outgoing_version: 1,
            successor: a,
            successor_version: 1,
            successor_position: None,
            department_version: Some(2),
            departure: Departure::Transfer(Assignment {
                manager_id: Some(a),
                ..post
            }),
        };
        let next = svc.handover(plan).await.unwrap();
        assert_eq!(next.snapshot().department_id, job.department_id);
        assert_eq!(svc.root_leader().await.unwrap(), Some(a));
        assert_eq!(svc.direct_manager(root).await.unwrap(), Some(a));
        assert_eq!(svc.direct_manager(b).await.unwrap(), Some(a));
        for (from, to, departure) in [(a, b, Departure::Suspend), (b, root, Departure::End)] {
            let dept = svc.department(job.department_id).await.unwrap();
            let reports = svc.direct_reports(from).await.unwrap();
            let version = reports
                .iter()
                .find(|e| e.snapshot().id == to)
                .unwrap()
                .snapshot()
                .version;
            plan = Succession {
                outgoing: from,
                outgoing_version: plan.successor_version + 1,
                successor: to,
                successor_version: version,
                department_version: Some(dept.version),
                departure,
                ..plan
            };
            svc.handover(plan).await.unwrap();
            assert_eq!(svc.root_leader().await.unwrap(), Some(to));
            assert_eq!(
                svc.department_leader(job.department_id).await.unwrap(),
                Some(to)
            );
            svc.validate_reporting().await.unwrap();
        }
        assert!(svc.resume(a, 3).await.is_err());
    }
    with_db(check).await;
}
