use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::{
    memory::{Draft, MemoryError, MemoryService},
    organization::Assignment,
};
use ai_company_domain::{
    identity::MemoryId,
    memory::{Layer::*, Retire},
};
use ai_company_persistence::Database;

#[tokio::test]
async fn private_memory_lifecycle() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (agent, first) = org.hire(profile("员工"), job).await.unwrap();
        let id = first.snapshot().id;
        let me = MemoryService::new(db, id);
        let other = MemoryService::new(db, boss);
        let experience = me
            .save(Draft {
                layer: Experience,
                key: "meeting-1",
                content: "确定地图分块",
                sources: &[],
                expected: 0,
            })
            .await
            .unwrap();
        let atom = me
            .save(Draft {
                layer: Atom,
                key: "size",
                content: "地图 256",
                sources: &[experience.id],
                expected: 0,
            })
            .await
            .unwrap();
        let scene = me
            .save(Draft {
                layer: Scene,
                key: "地图",
                content: "加载优化",
                sources: &[atom.id],
                expected: 0,
            })
            .await
            .unwrap();
        me.save(Draft {
            layer: Profile,
            key: "profile",
            content: "性能优化经验",
            sources: &[scene.id],
            expected: 0,
        })
        .await
        .unwrap();
        assert_eq!(
            me.current(Profile, "profile")
                .await
                .unwrap()
                .unwrap()
                .sources,
            vec![scene.id]
        );
        assert_eq!(
            me.revision(scene.id).await.unwrap().unwrap().sources,
            vec![atom.id]
        );
        assert!(other.search(Atom, "地图", 5).await.unwrap().is_empty());
        assert!(other.revision(atom.id).await.unwrap().is_none());
        assert!(matches!(
            other.retire(atom.id, Retire::Forget).await,
            Err(MemoryError::Conflict)
        ));
        let foreign = other
            .save(Draft {
                layer: Experience,
                key: "meeting-1",
                content: "另一视角",
                sources: &[],
                expected: 0,
            })
            .await
            .unwrap();
        let update = async |source: MemoryId| {
            me.save(Draft {
                layer: Atom,
                key: "size",
                content: "地图 512",
                sources: &[source],
                expected: 1,
            })
            .await
        };
        assert!(matches!(
            update(foreign.id).await,
            Err(MemoryError::Invalid)
        ));
        assert!(matches!(update(scene.id).await, Err(MemoryError::Invalid)));
        assert_eq!(me.current(Atom, "size").await.unwrap().unwrap().id, atom.id);
        let revised = match tokio::join!(update(experience.id), update(experience.id)) {
            (Ok(m), Err(MemoryError::Conflict)) | (Err(MemoryError::Conflict), Ok(m)) => m,
            r => panic!("{r:?}"),
        };
        assert_eq!(revised.version, 2);
        assert_eq!(me.search(Atom, "地图", 5).await.unwrap().len(), 1);
        assert!(me.search(Atom, "256", 5).await.unwrap().is_empty());
        assert_eq!(
            me.revision(atom.id).await.unwrap().unwrap().content,
            "地图 256"
        );
        me.retire(revised.id, Retire::Archive).await.unwrap();
        assert!(me.current(Atom, "size").await.unwrap().is_none());
        assert!(me.revision(revised.id).await.unwrap().is_some());
        let work = me
            .save(Draft {
                layer: Work,
                key: "task-1",
                content: "准备测试",
                sources: &[],
                expected: 0,
            })
            .await
            .unwrap();
        org.suspend(id, 1).await.unwrap();
        assert!(matches!(
            me.current(Work, "task-1").await,
            Err(MemoryError::Inactive)
        ));
        assert!(matches!(
            me.retire(work.id, Retire::Forget).await,
            Err(MemoryError::Inactive)
        ));
        org.resume(id, 2).await.unwrap();
        org.end_employment(id, 3).await.unwrap();
        let new = org.rehire(agent.id, job).await.unwrap();
        assert!(matches!(
            me.revision(work.id).await,
            Err(MemoryError::Inactive)
        ));
        let back = MemoryService::new(db, new.snapshot().id);
        assert_eq!(
            back.current(Work, "task-1").await.unwrap().unwrap().id,
            work.id
        );
        back.retire(work.id, Retire::Forget).await.unwrap();
        assert!(back.revision(work.id).await.unwrap().is_none());
    }
    with_db(check).await;
}
