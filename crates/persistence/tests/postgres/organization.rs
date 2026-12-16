use super::with_db;
use ai_company_application::organization::{OrganizationError as Error, OrganizationService};
use ai_company_application::ports::StoreError;
use ai_company_domain::{DepartmentId, EntityStatus, HumanId};
use ai_company_persistence::Database;
use tokio::sync::Barrier;

pub(super) async fn human(db: &Database) -> HumanId {
    HumanId::from_uuid(
        sqlx::query_scalar(
            "INSERT INTO human_principals(display_name) VALUES('owner') RETURNING id",
        )
        .fetch_one(db.pool())
        .await
        .unwrap(),
    )
}

pub(super) async fn audits(db: &Database) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_records")
        .fetch_one(db.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn initialization_is_atomic_and_owner_only() {
    async fn check(db: &Database) {
        let owner = human(db).await;
        let service = OrganizationService::new(db, owner);
        // 让最后一步审计失败，确认公司和根部门也被回滚。
        sqlx::query("ALTER TABLE audit_records ADD CONSTRAINT reject_init CHECK(action <> 'company.initialized')").execute(db.pool()).await.unwrap();
        assert!(matches!(
            service.initialize("测试", "说明", "总部").await,
            Err(Error::Store(StoreError::Constraint(_)))
        ));
        sqlx::query("ALTER TABLE audit_records DROP CONSTRAINT reject_init")
            .execute(db.pool())
            .await
            .unwrap();
        let gate = Barrier::new(2);
        let init = async || {
            gate.wait().await;
            service.initialize("测试", "说明", "总部").await
        };
        let (a, b) = tokio::join!(init(), init());
        let (company, root) = match (a, b) {
            (Ok(pair), Err(Error::Store(StoreError::CompanyExists)))
            | (Err(Error::Store(StoreError::CompanyExists)), Ok(pair)) => pair,
            other => panic!("unexpected initialization result: {other:?}"),
        };
        assert_eq!(company.owner_id, owner);
        assert_eq!(company, service.company().await.unwrap());
        assert_eq!(root.parent_id, None);
        assert_eq!(service.departments().await.unwrap(), vec![root]);
        let outsider = OrganizationService::new(db, human(db).await);
        assert!(matches!(outsider.company().await, Err(Error::Forbidden)));
        assert!(matches!(
            outsider.create_position("岗位", vec![]).await,
            Err(Error::Forbidden)
        ));
        sqlx::query("UPDATE human_principals SET status='disabled' WHERE id=$1")
            .bind(owner.into_uuid())
            .execute(db.pool())
            .await
            .unwrap();
        assert!(matches!(service.company().await, Err(Error::Forbidden)));
        assert_eq!(audits(db).await, 1);
    }
    with_db(check).await;
}

#[tokio::test]
async fn tree_moves_preserve_one_root_and_reject_cycles() {
    async fn check(db: &Database) {
        let svc = OrganizationService::new(db, human(db).await);
        let (_, root) = svc.initialize("公司", "", "总部").await.unwrap();
        let a = svc.create_department(root.id, "A", "").await.unwrap();
        let b = svc.create_department(a.id, "B", "").await.unwrap();
        let c = svc.create_department(b.id, "C", "").await.unwrap();
        assert_eq!(
            svc.department_tree().await.unwrap().children[0].children[0].children[0].department,
            c
        );
        for parent in [a.id, c.id] {
            assert!(matches!(
                svc.update_department(a.id, 1, "A", "", Some(parent)).await,
                Err(Error::DepartmentCycle)
            ));
        }
        assert!(matches!(
            svc.update_department(a.id, 1, "A", "", None).await,
            Err(Error::InvalidRoot)
        ));
        assert!(matches!(
            svc.update_department(root.id, 1, "总部", "", Some(c.id))
                .await,
            Err(Error::InvalidRoot)
        ));
        assert!(matches!(
            svc.create_department(DepartmentId::generate(), "X", "")
                .await,
            Err(Error::DepartmentNotFound)
        ));
        for id in [root.id, a.id] {
            assert!(matches!(
                svc.archive_department(id, 1).await,
                Err(Error::ArchiveBlocked)
            ));
        }
        assert_eq!(audits(db).await, 4);
        let moved = svc
            .update_department(c.id, 1, "C2", "新描述", Some(root.id))
            .await
            .unwrap();
        assert_eq!(moved.parent_id, Some(root.id));
        assert_eq!(svc.department(c.id).await.unwrap(), moved);
        assert!(matches!(
            svc.archive_department(c.id, 1).await,
            Err(Error::Store(StoreError::StaleVersion))
        ));
        svc.archive_department(b.id, 1).await.unwrap();
        assert!(matches!(
            svc.create_department(b.id, "X", "").await,
            Err(Error::Archived)
        ));
        assert!(matches!(
            svc.update_department(c.id, 2, "C", "", Some(b.id)).await,
            Err(Error::Archived)
        ));
        svc.archive_department(a.id, 1).await.unwrap();
        let tree = svc.department_tree().await.unwrap();
        assert_eq!(tree.children.len(), 1);
        assert_eq!(tree.children[0].department, moved);
        assert_eq!(svc.departments().await.unwrap().len(), 4);
        assert_eq!(audits(db).await, 7);
        let change:(String,String)=sqlx::query_as("SELECT before->>'name',after->>'name' FROM audit_records WHERE action='department.updated'").fetch_one(db.pool()).await.unwrap();
        assert_eq!(change, ("C".into(), "C2".into()));
    }
    with_db(check).await;
}

#[tokio::test]
async fn concurrent_moves_cannot_create_a_cycle() {
    async fn check(db: &Database) {
        let svc = OrganizationService::new(db, human(db).await);
        let (_, root) = svc.initialize("公司", "", "总部").await.unwrap();
        let a = svc.create_department(root.id, "A", "").await.unwrap();
        let b = svc.create_department(root.id, "B", "").await.unwrap();
        let gate = Barrier::new(2);
        let attempt = async |id, parent, title: &str| {
            gate.wait().await;
            svc.update_department(id, 1, title, "", Some(parent)).await
        };
        let results = tokio::join!(attempt(a.id, b.id, "A"), attempt(b.id, a.id, "B"));
        assert!(matches!(
            results,
            (Ok(_), Err(Error::DepartmentCycle)) | (Err(Error::DepartmentCycle), Ok(_))
        ));
        assert_eq!(svc.department_tree().await.unwrap().children.len(), 1);
        assert_eq!(audits(db).await, 4);
    }
    with_db(check).await;
}

#[tokio::test]
async fn archive_requires_all_employments_to_end() {
    async fn check(db: &Database) {
        let svc = OrganizationService::new(db, human(db).await);
        let (_, root) = svc.initialize("公司", "", "总部").await.unwrap();
        let dept = svc.create_department(root.id, "技术部", "").await.unwrap();
        assert!(matches!(
            svc.create_position("  ", vec![]).await,
            Err(Error::BlankName)
        ));
        let p = svc.create_position("开发", vec![]).await.unwrap();
        let p = svc
            .update_position(p.id, 1, "工程师", vec!["开发".into(), "测试".into()])
            .await
            .unwrap();
        assert_eq!(svc.position(p.id).await.unwrap(), p);
        assert_eq!(svc.positions().await.unwrap(), vec![p.clone()]);
        assert!(matches!(
            svc.update_position(p.id, 1, "过期", vec![]).await,
            Err(Error::Store(StoreError::StaleVersion))
        ));
        // 构造任职数据，招聘服务属于 T05。
        sqlx::query(
            "WITH a AS (INSERT INTO agents(name) VALUES ('Alice') RETURNING id)
            INSERT INTO employments(agent_id,department_id,position_id) SELECT id,$1,$2 FROM a",
        )
        .bind(dept.id.into_uuid())
        .bind(p.id.into_uuid())
        .execute(db.pool())
        .await
        .unwrap();
        for status in ["active", "suspended"] {
            sqlx::query("UPDATE employments SET status=$1")
                .bind(status)
                .execute(db.pool())
                .await
                .unwrap();
            assert!(matches!(
                svc.archive_department(dept.id, 1).await,
                Err(Error::ArchiveBlocked)
            ));
            assert!(matches!(
                svc.archive_position(p.id, 2).await,
                Err(Error::ArchiveBlocked)
            ));
        }
        assert_eq!(audits(db).await, 4);
        sqlx::query("UPDATE employments SET status='ended',ended_at=now()")
            .execute(db.pool())
            .await
            .unwrap();
        svc.archive_department(dept.id, 1).await.unwrap();
        let archived = svc.archive_position(p.id, 2).await.unwrap();
        assert_eq!(archived.status, EntityStatus::Archived);
        assert!(matches!(
            svc.update_position(p.id, 3, "修改", vec![]).await,
            Err(Error::Archived)
        ));
        assert_eq!(audits(db).await, 6);
        let history: i64 =
            sqlx::query_scalar("SELECT count(*) FROM employments WHERE status='ended'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(history, 1);
    }
    with_db(check).await;
}
