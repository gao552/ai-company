use super::{
    employees::profile,
    organization::{audits, human},
    with_db,
};
use ai_company_application::{
    document::{Change, DocumentError, DocumentService, Draft, Reader},
    memory::MemoryService,
    organization::{Assignment, OrganizationService},
    ports::StoreError,
};
use ai_company_domain::{document::Audience, memory::Layer};
use ai_company_persistence::Database;

fn draft(audience: Audience) -> Draft<'static> {
    Draft {
        title: "工作规范",
        content: "先核实来源",
        audience,
    }
}

#[tokio::test]
async fn document_visibility_tracks_current_assignment() {
    async fn check(db: &Database) {
        let owner = human(db).await;
        let org = OrganizationService::new(db, owner);
        let (_, root) = org.initialize("公司", "", "总部").await.unwrap();
        let team = org.create_department(root.id, "研发", "").await.unwrap();
        let manager = org.create_position("经理", vec![]).await.unwrap();
        let developer = org.create_position("开发", vec![]).await.unwrap();
        let root_job = Assignment {
            department_id: root.id,
            position_id: manager.id,
            manager_id: None,
        };
        let (_, boss) = org.hire(profile("老板"), root_job).await.unwrap();
        let job = Assignment {
            department_id: team.id,
            position_id: developer.id,
            manager_id: Some(boss.snapshot().id),
        };
        let (_, worker) = org.hire(profile("员工"), job).await.unwrap();
        let id = worker.snapshot().id;
        let admin = DocumentService::new(db, Reader::Owner(owner));
        let staff = DocumentService::new(db, Reader::Employee(id));
        let outsider = DocumentService::new(db, Reader::Owner(human(db).await));
        let before = audits(db).await;
        for unauthorized in [&staff, &outsider] {
            assert!(matches!(
                unauthorized
                    .change(Change::Publish(draft(Audience::Company)))
                    .await,
                Err(DocumentError::Forbidden)
            ));
        }
        let mut docs = vec![];
        for scope in [
            Audience::Company,
            Audience::Department(team.id),
            Audience::Position(developer.id),
            Audience::Assignment(team.id, developer.id),
        ] {
            docs.push(
                admin
                    .change(Change::Publish(draft(scope)))
                    .await
                    .unwrap()
                    .id,
            );
        }
        assert_eq!(audits(db).await, before + 4);
        assert!(outsider.catalog().await.unwrap().is_empty());
        assert_eq!(staff.catalog().await.unwrap().len(), 4);
        assert_eq!(
            staff.read(docs[3]).await.unwrap().unwrap().content,
            "先核实来源"
        );
        assert!(MemoryService::new(db, id)
            .search(Layer::Experience, "", 10)
            .await
            .unwrap()
            .is_empty());
        org.reassign(
            id,
            1,
            Assignment {
                department_id: root.id,
                ..job
            },
        )
        .await
        .unwrap();
        assert_eq!(staff.catalog().await.unwrap().len(), 2);
        assert!(staff.read(docs[1]).await.unwrap().is_none());
        assert!(staff.read(docs[2]).await.unwrap().is_some());
        assert!(staff.read(docs[3]).await.unwrap().is_none());
        org.reassign(
            id,
            2,
            Assignment {
                position_id: manager.id,
                ..job
            },
        )
        .await
        .unwrap();
        assert!(staff.read(docs[1]).await.unwrap().is_some());
        assert!(staff.read(docs[2]).await.unwrap().is_none());
        assert!(staff.read(docs[3]).await.unwrap().is_none());
        let changed = admin
            .change(Change::Revise(
                docs[0],
                1,
                draft(Audience::Department(root.id)),
            ))
            .await
            .unwrap();
        assert_eq!(changed.version, 2);
        assert!(staff.read(docs[0]).await.unwrap().is_none());
        assert!(matches!(
            admin.change(Change::Withdraw(docs[0], 1)).await,
            Err(DocumentError::Store(StoreError::StaleVersion))
        ));
        admin.change(Change::Withdraw(docs[1], 1)).await.unwrap();
        assert!(staff.read(docs[1]).await.unwrap().is_none());
        assert!(staff.catalog().await.unwrap().is_empty());
        admin
            .change(Change::Revise(docs[0], 2, draft(Audience::Company)))
            .await
            .unwrap();
        assert!(staff.read(docs[0]).await.unwrap().is_some());
        org.suspend(id, 3).await.unwrap();
        assert!(staff.catalog().await.unwrap().is_empty());
        assert!(staff.read(docs[0]).await.unwrap().is_none());
    }
    with_db(check).await;
}
