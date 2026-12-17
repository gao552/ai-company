use super::{
    employees::{profile, setup},
    with_db, Database, StoreError,
};
use ai_company_application::{
    organization::Assignment,
    runtime::{Outcome, RuntimeStore, Step, Work},
};

#[tokio::test]
async fn runtime_checkpoint_is_private_and_resumable() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let (employee, job) = org
            .hire(
                profile("开发"),
                Assignment {
                    manager_id: Some(boss),
                    ..root
                },
            )
            .await
            .unwrap();
        let actor = job.snapshot().id;
        let id = db
            .enqueue(
                actor,
                Work::Meeting {
                    topic: "确认接口",
                    interface: "数值字段",
                },
            )
            .await
            .unwrap();
        assert_eq!(db.ready_agents().await.unwrap(), vec![employee.id]);
        let first = db.next_job(employee.id).await.unwrap().unwrap();
        let step = Step {
            outcome: Outcome::Wait,
            progress: "等待格式".into(),
            input_tokens: 123,
            output_tokens: 9,
        };
        db.checkpoint(&first, &step).await.unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
        assert!(db.status(boss, id).await.unwrap().is_none());
        assert!(db.resume(boss, id).await.is_err());
        db.resume(actor, id).await.unwrap();
        assert!(matches!(
            db.checkpoint(&first, &step).await,
            Err(StoreError::StaleVersion)
        ));
        let second = db.next_job(employee.id).await.unwrap().unwrap();
        assert_eq!(second.progress, "等待格式");
        assert_eq!(second.prompt, first.prompt);
        org.suspend(actor, 1).await.unwrap();
        assert!(db.status(actor, id).await.unwrap().is_none());
        assert!(db.checkpoint(&second, &step).await.is_err());
        assert!(db.ready_agents().await.unwrap().is_empty());
        org.resume(actor, 2).await.unwrap();
        db.checkpoint(
            &second,
            &Step {
                outcome: Outcome::Done,
                progress: "完成".into(),
                ..step
            },
        )
        .await
        .unwrap();
        let result = db.status(actor, id).await.unwrap().unwrap();
        assert_eq!(result.state, "done");
        assert_eq!(
            (result.steps, result.input_tokens, result.output_tokens),
            (2, 246, 18)
        );
        assert!(db.resume(actor, id).await.is_err());
    }
    with_db(check).await;
}

#[tokio::test]
async fn runtime_scopes_separate_execution_review_and_integration() {
    use ai_company_application::task::{Proposal, TaskService};
    use ai_company_domain::{
        task::{Action::*, Participant::*},
        HumanId,
    };
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (a, first) = org.hire(profile("算法"), job).await.unwrap();
        let (_, second) = org.hire(profile("美术"), job).await.unwrap();
        let math = first.snapshot().id;
        let art = second.snapshot().id;
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let ceo = TaskService::new(db, Human(owner));
        let lead = TaskService::new(db, Employee(boss));
        let main = ceo
            .propose(Proposal {
                parent: None,
                candidate: boss,
                objective: "完整原始需求".into(),
                criteria: "验收".into(),
                dependencies: vec![],
            })
            .await
            .unwrap();
        lead.change(main.id, 1, Accept).await.unwrap();
        assert!(db.enqueue(boss, Work::Execute(main.id)).await.is_err());
        db.enqueue(boss, Work::Plan(main.id)).await.unwrap();
        lead.change(main.id, 2, RecordKickoff("会上的错误猜测".into()))
            .await
            .unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
        let mut children = vec![];
        for (person, goal) in [(math, "计算糖果"), (art, "绘制飞机")] {
            let t = lead
                .propose(Proposal {
                    parent: Some(main.id),
                    candidate: person,
                    objective: goal.into(),
                    criteria: "本项验收".into(),
                    dependencies: vec![],
                })
                .await
                .unwrap();
            TaskService::new(db, Employee(person))
                .change(t.id, 1, Accept)
                .await
                .unwrap();
            children.push(t.id);
        }
        assert!(db.enqueue(boss, Work::Execute(main.id)).await.is_err());
        assert!(db.enqueue(art, Work::Execute(children[0])).await.is_err());
        assert!(db.enqueue(math, Work::Execute(children[1])).await.is_err());
        assert!(db.enqueue(boss, Work::Integrate(main.id)).await.is_err());
        db.enqueue(math, Work::Execute(children[0])).await.unwrap();
        let work = db.next_job(a.id).await.unwrap().unwrap();
        let input: serde_json::Value = serde_json::from_str(&work.prompt).unwrap();
        assert_eq!(
            input,
            serde_json::json!({"objective":"计算糖果","criteria":"本项验收"})
        );
        for (i, person) in [math, art].into_iter().enumerate() {
            let id = children[i];
            TaskService::new(db, Employee(person))
                .change(id, 2, Submit(format!("成果{i}")))
                .await
                .unwrap();
            assert!(db
                .enqueue(if i == 0 { art } else { math }, Work::Review(id))
                .await
                .is_err());
            db.enqueue(boss, Work::Review(id)).await.unwrap();
            lead.change(id, 3, Approve).await.unwrap();
        }
        assert!(db.next_job(a.id).await.unwrap().is_none());
        let id = db.enqueue(boss, Work::Integrate(main.id)).await.unwrap();
        let actor = db.ready_agents().await.unwrap()[0];
        let result = db.next_job(actor).await.unwrap().unwrap();
        assert_eq!(result.id, id);
        assert!(result.prompt.contains("成果0") && result.prompt.contains("成果1"));
        assert!(!result.prompt.contains("错误猜测"));
    }
    with_db(check).await;
}

#[tokio::test]
async fn plans_wait_for_staff_then_propose_without_auto_accepting() {
    use ai_company_application::task::{Proposal, TaskService};
    use ai_company_domain::{
        task::{Action::*, Participant::*, State},
        HumanId,
    };
    use serde_json::json;
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        org.set_department_leader(root.department_id, 1, Some(boss))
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
        let main = ceo
            .propose(Proposal {
                parent: None,
                candidate: boss,
                objective: "交付方案".into(),
                criteria: "附验收结果".into(),
                dependencies: vec![],
            })
            .await
            .unwrap();
        lead.change(main.id, 1, Accept).await.unwrap();
        let plan = |owner| {
            Step{outcome:Outcome::Done,progress:json!({"packages":[{"owner":owner,"objective":"独立求解并自检","criteria":"给出证明"}]}).to_string(),input_tokens:5,output_tokens:7}
        };
        let id = db.enqueue(boss, Work::Plan(main.id)).await.unwrap();
        let agent = db.ready_agents().await.unwrap()[0];
        let first = db.next_job(agent).await.unwrap().unwrap();
        db.checkpoint(&first, &plan(json!({"vacancy":"算法工程师"})))
            .await
            .unwrap();
        assert_eq!(db.status(boss, id).await.unwrap().unwrap().state, "waiting");
        assert_eq!(lead.tasks().await.unwrap().len(), 1);
        let (_, hire) = org
            .hire(
                profile("算法员工"),
                Assignment {
                    manager_id: Some(boss),
                    ..root
                },
            )
            .await
            .unwrap();
        let employee = hire.snapshot().id;
        db.resume(boss, id).await.unwrap();
        let second = db.next_job(agent).await.unwrap().unwrap();
        assert!(second.prompt.contains(&employee.to_string()));
        let valid = plan(json!({"report":employee.into_uuid()}));
        db.checkpoint(&second, &valid).await.unwrap();
        assert_eq!(db.status(boss, id).await.unwrap().unwrap().state, "waiting");
        lead.change(main.id, 2, RecordKickoff("确定接口".into()))
            .await
            .unwrap();
        let invalid = db.enqueue(boss, Work::Plan(main.id)).await.unwrap();
        let third = db.next_job(agent).await.unwrap().unwrap();
        db.checkpoint(&third, &plan(json!({"report":boss.into_uuid()})))
            .await
            .unwrap();
        assert_eq!(
            db.status(boss, invalid).await.unwrap().unwrap().state,
            "failed"
        );
        assert_eq!(lead.tasks().await.unwrap().len(), 1);
        let ready = db.enqueue(boss, Work::Plan(main.id)).await.unwrap();
        let fourth = db.next_job(agent).await.unwrap().unwrap();
        db.checkpoint(&fourth, &valid).await.unwrap();
        assert_eq!(db.status(boss, ready).await.unwrap().unwrap().state, "done");
        assert!(db.checkpoint(&fourth, &valid).await.is_err());
        let tasks = TaskService::new(db, Employee(employee))
            .tasks()
            .await
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].candidate, Some(employee));
        assert_eq!(tasks[0].assignee, None);
        assert_eq!(tasks[0].state, State::Proposed);
        assert_eq!(tasks[0].reviewer, Employee(boss));
    }
    with_db(check).await;
}
