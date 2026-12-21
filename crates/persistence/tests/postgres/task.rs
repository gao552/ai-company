use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::{
    organization::Assignment,
    ports::StoreError,
    task::{Proposal, TaskError, TaskService},
};
use ai_company_domain::{
    calendar::Kickoff,
    identity::TaskId,
    task::{Action::*, Participant::*, State},
    EmploymentId, HumanId,
};
use ai_company_persistence::Database;

fn proposal(parent: Option<TaskId>, candidate: EmploymentId, objective: &str) -> Proposal {
    Proposal {
        parent,
        candidate,
        objective: objective.into(),
        criteria: "通过测试".into(),
        dependencies: vec![],
    }
}

#[tokio::test]
async fn task_delivery_and_transfer() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (_, a) = org.hire(profile("甲"), job).await.unwrap();
        let (_, b) = org.hire(profile("乙"), job).await.unwrap();
        let a = a.snapshot().id;
        let b = b.snapshot().id;
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let ceo = TaskService::new(db, Human(owner));
        let lead = TaskService::new(db, Employee(boss));
        let art = TaskService::new(db, Employee(a));
        let dev = TaskService::new(db, Employee(b));
        let root = ceo
            .propose(proposal(None, boss, "制作地图"))
            .await
            .unwrap()
            .id;
        assert!(art.tasks().await.unwrap().is_empty());
        assert!(matches!(art.history(root).await, Err(TaskError::NotFound)));
        org.set_department_leader(job.department_id, 1, Some(boss))
            .await
            .unwrap();
        let accepted = lead.change(root, 1, Accept).await.unwrap();
        assert_eq!(accepted.pending_kickoff, Some(Kickoff::Department));
        assert!(matches!(
            lead.propose(proposal(Some(root), a, "提前拆分")).await,
            Err(TaskError::KickoffRequired)
        ));
        assert!(matches!(
            lead.change(root, 2, Submit("提前交付".into())).await,
            Err(TaskError::KickoffRequired)
        ));
        assert!(ceo
            .change(root, 2, RecordKickoff("代填".into()))
            .await
            .is_err());
        assert!(lead
            .change(root, 2, RecordKickoff(" ".into()))
            .await
            .is_err());
        lead.change(root, 2, RecordKickoff("先确定格式，再验证加载器".into()))
            .await
            .unwrap();
        let format = lead
            .propose(proposal(Some(root), a, "确定接口"))
            .await
            .unwrap()
            .id;
        art.change(format, 1, Discuss("先明确数据格式".into()))
            .await
            .unwrap();
        art.change(format, 2, Decline("范围太大".into()))
            .await
            .unwrap();
        lead.change(
            format,
            3,
            Revise {
                objective: "确定地图格式".into(),
                criteria: "提供样例".into(),
                candidate: a,
            },
        )
        .await
        .unwrap();
        art.change(format, 4, Accept).await.unwrap();
        let mut p = proposal(Some(root), b, "加载地图");
        p.dependencies.push(root);
        assert!(matches!(lead.propose(p).await, Err(TaskError::Invalid)));
        let mut p = proposal(Some(root), b, "加载地图");
        p.dependencies.push(format);
        let load = lead.propose(p).await.unwrap().id;
        assert_eq!(ceo.tasks().await.unwrap().len(), 1);
        assert_eq!(lead.tasks().await.unwrap().len(), 3);
        dev.change(load, 1, Accept).await.unwrap();
        assert!(matches!(
            dev.change(load, 2, Submit("加载器".into())).await,
            Err(TaskError::Unfinished)
        ));
        assert!(matches!(
            lead.change(root, 3, Submit("地图".into())).await,
            Err(TaskError::Unfinished)
        ));
        art.change(format, 5, Block("需要协助".into()))
            .await
            .unwrap();
        let offer = lead.change(format, 6, OfferTransfer(b)).await.unwrap();
        assert_eq!(offer.assignee, Some(a));
        let refused = dev
            .change(format, 7, Decline("工作量大".into()))
            .await
            .unwrap();
        assert_eq!(refused.assignee, Some(a));
        lead.change(format, 8, OfferTransfer(b)).await.unwrap();
        let (x, y) = tokio::join!(dev.change(format, 9, Accept), dev.change(format, 9, Accept));
        let acquired = match (x, y) {
            (Ok(t), Err(TaskError::Store(StoreError::StaleVersion)))
            | (Err(TaskError::Store(StoreError::StaleVersion)), Ok(t)) => t,
            pair => panic!("{pair:?}"),
        };
        assert_eq!(acquired.assignee, Some(b));
        assert!(matches!(
            art.change(format, 10, Submit("旧负责人".into())).await,
            Err(TaskError::NotFound)
        ));
        dev.change(format, 10, Submit("样例".into())).await.unwrap();
        assert!(dev.change(format, 11, Approve(None)).await.is_err());
        lead.change(format, 11, Approve(None)).await.unwrap();
        dev.change(load, 2, Submit("初版".into())).await.unwrap();
        lead.change(load, 3, Return("缺少测试".into()))
            .await
            .unwrap();
        dev.change(load, 4, Submit("含测试".into())).await.unwrap();
        lead.change(load, 5, Approve(None)).await.unwrap();
        let events = lead.history(load).await.unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(events[2].snapshot["delivery"], "初版");
        assert_eq!(events[3].note, "缺少测试");
        assert_eq!(ceo.tasks().await.unwrap()[0].state, State::Working);
        lead.change(root, 3, Submit("集成地图".into()))
            .await
            .unwrap();
        assert!(lead
            .propose(proposal(Some(root), a, "额外工作"))
            .await
            .is_err());
        assert_eq!(
            ceo.change(root, 4, Approve(None)).await.unwrap().state,
            State::Completed
        );
        assert!(lead.change(root, 5, Resume).await.is_err());
        org.suspend(b, 1).await.unwrap();
        assert!(matches!(dev.tasks().await, Err(TaskError::Forbidden)));
    }
    with_db(check).await;
}

#[tokio::test]
async fn task_split_serializes_with_submission() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let (_, a) = org
            .hire(
                profile("甲"),
                Assignment {
                    manager_id: Some(boss),
                    ..root
                },
            )
            .await
            .unwrap();
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let ceo = TaskService::new(db, Human(owner));
        let lead = TaskService::new(db, Employee(boss));
        let worker = TaskService::new(db, Employee(a.snapshot().id));
        let top = ceo.propose(proposal(None, boss, "游戏")).await.unwrap().id;
        lead.change(top, 1, Accept).await.unwrap();
        let adjust = || Revise {
            objective: "游戏原型".into(),
            criteria: "可运行".into(),
            candidate: boss,
        };
        let pending = ceo.change(top, 2, adjust()).await.unwrap();
        assert_eq!(pending.objective, "游戏");
        assert!(ceo.change(top, 3, Accept).await.is_err());
        let rejected = lead
            .change(top, 3, Decline("需要先商量".into()))
            .await
            .unwrap();
        assert_eq!(rejected.criteria, "通过测试");
        ceo.change(top, 4, adjust()).await.unwrap();
        let agreed = lead.change(top, 5, Accept).await.unwrap();
        assert_eq!(agreed.objective, "游戏原型");
        assert_eq!(agreed.criteria, "可运行");
        assert!(agreed.amendment.is_none());
        assert_eq!(agreed.pending_kickoff, Some(Kickoff::Team));
        lead.change(top, 6, RecordKickoff("小组确定交付范围".into()))
            .await
            .unwrap();
        let sub = lead
            .propose(proposal(Some(top), a.snapshot().id, "地图"))
            .await
            .unwrap()
            .id;
        worker.change(sub, 1, Accept).await.unwrap();
        assert!(matches!(
            worker.propose(proposal(Some(sub), boss, "向上派单")).await,
            Err(TaskError::Forbidden)
        ));
        let (_, report) = org
            .hire(
                profile("乙"),
                Assignment {
                    manager_id: Some(a.snapshot().id),
                    ..root
                },
            )
            .await
            .unwrap();
        let (split, submit) = tokio::join!(
            worker.propose(proposal(Some(sub), report.snapshot().id, "地图规范")),
            worker.change(sub, 2, Submit("地图".into()))
        );
        assert!(matches!(
            (split, submit),
            (Ok(_), Err(TaskError::Unfinished)) | (Err(TaskError::Forbidden), Ok(_))
        ));
    }
    with_db(check).await;
}
