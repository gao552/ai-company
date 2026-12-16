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
