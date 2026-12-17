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
        db.resume(boss, id).await.unwrap();
        let retry = db.next_job(agent).await.unwrap().unwrap();
        db.checkpoint(&retry, &plan(json!({"vacancy":"算法工程师"})))
            .await
            .unwrap();
        let roles:Vec<String>=sqlx::query_scalar("SELECT role_title FROM hiring_requests WHERE related_task_id=$1 AND requester_employment_id=$2 AND status='pending'")
            .bind(main.id.into_uuid()).bind(boss.into_uuid()).fetch_all(db.pool()).await.unwrap();
        assert_eq!(roles, ["算法工程师"]);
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

#[tokio::test]
async fn shared_meeting_scoped_delegation_and_clean_execution() {
    use ai_company_application::{
        context::{ContextBuilder, Requirement, Source, TaskBrief},
        task::{Proposal, TaskService, TaskStore},
    };
    use ai_company_domain::{
        task::{Action::*, Participant::*},
        HumanId,
    };
    use serde_json::json;
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let hire = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (math_agent, m) = org.hire(profile("算法"), hire).await.unwrap();
        let (art_agent, a) = org.hire(profile("美术"), hire).await.unwrap();
        let (math, art) = (m.snapshot().id, a.snapshot().id);
        let owner = Human(HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        ));
        let source = Source {
            id: uuid::Uuid::new_v4(),
            version: 1,
        };
        let document = || {
            serde_json::from_value::<Requirement>(json!({
            "content":"画鹈鹕骑车。计算糖果，苹果 7、桃子 9。会议私有备注。",
            "fragments":[{"key":"scene","text":"画鹈鹕骑车。"},{"key":"math","text":"计算糖果，苹果 7、桃子 9。"}]
        })).unwrap()
        };
        db.publish_requirement(owner, source.clone(), document())
            .await
            .unwrap();
        for (emp, agent) in [(math, math_agent.id), (art, art_agent.id)] {
            db.enqueue(
                emp,
                Work::Meeting {
                    topic: &document().content,
                    interface: "会议私有备注",
                },
            )
            .await
            .unwrap();
            let job = db.next_job(agent).await.unwrap().unwrap();
            assert!(job.prompt.contains("鹈鹕") && job.prompt.contains("糖果"));
            db.checkpoint(
                &job,
                &Step {
                    outcome: Outcome::Done,
                    progress: "会议上的错误猜测".into(),
                    input_tokens: 1,
                    output_tokens: 1,
                },
            )
            .await
            .unwrap();
        }
        let lead = TaskService::new(db, Employee(boss));
        let root = TaskService::new(db, owner)
            .propose_brief(
                None,
                Proposal {
                    parent: None,
                    candidate: boss,
                    objective: "总任务".into(),
                    criteria: "总验收".into(),
                    dependencies: vec![],
                },
                Some(TaskBrief {
                    source: Some(source),
                    refs: vec!["math".into(), "scene".into()],
                    outputs: vec!["成品".into()],
                    checks: vec![],
                }),
            )
            .await
            .unwrap();
        lead.change(root.id, 1, Accept).await.unwrap();
        lead.change(root.id, 2, RecordKickoff("部门纪要".into()))
            .await
            .unwrap();
        let split = |emp: ai_company_domain::EmploymentId, key: &str, goal: &str, output: &str| {
            json!({
                "owner":{"report":emp.into_uuid()},"objective":goal,"criteria":"自检",
                "brief":{"refs":[key],"outputs":[output],"checks":[{"origin":"manager","level":"preferred","text":"可选建议"}]}
            })
        };
        let scene = split(art, "scene", "创作插画", "result.svg");
        let calc = split(math, "math", "独立求解", "整数");
        let run = async |packages: serde_json::Value| {
            let id = db.enqueue(boss, Work::Plan(root.id)).await.unwrap();
            let agent = db.ready_agents().await.unwrap()[0];
            let job = db.next_job(agent).await.unwrap().unwrap();
            db.checkpoint(
                &job,
                &Step {
                    outcome: Outcome::Done,
                    progress: json!({"packages":packages}).to_string(),
                    input_tokens: 1,
                    output_tokens: 1,
                },
            )
            .await
            .unwrap();
            db.status(boss, id).await.unwrap().unwrap().state
        };
        assert_eq!(run(json!([scene])).await, "failed");
        assert_eq!(run(json!([scene, calc, calc])).await, "failed");
        assert_eq!(lead.tasks().await.unwrap().len(), 1);
        assert_eq!(run(json!([scene, calc])).await, "done");
        for (emp, agent, expected) in [
            (
                art,
                art_agent.id,
                "创作插画\n\n画鹈鹕骑车。\n\n交付要求：result.svg\n\n验收条件：自检",
            ),
            (
                math,
                math_agent.id,
                "独立求解\n\n计算糖果，苹果 7、桃子 9。\n\n交付要求：整数\n\n验收条件：自检",
            ),
        ] {
            let svc = TaskService::new(db, Employee(emp));
            let id = svc.tasks().await.unwrap()[0].id;
            svc.change(id, 1, Accept).await.unwrap();
            assert!(db.enqueue(emp, Work::Reflect(id)).await.is_err());
            let run_id = db.enqueue(emp, Work::Execute(id)).await.unwrap();
            let job = db.next_job(agent).await.unwrap().unwrap();
            let input = ContextBuilder::model_input(&job).unwrap();
            assert_eq!(input.user, expected);
            let step = Step {
                outcome: Outcome::Wait,
                progress: "本次进度".into(),
                input_tokens: 1,
                output_tokens: 1,
            };
            db.checkpoint(&job, &step).await.unwrap();
            db.resume(emp, run_id).await.unwrap();
            let resumed = db.next_job(agent).await.unwrap().unwrap();
            assert_eq!(
                ContextBuilder::model_input(&resumed).unwrap().user,
                format!("{expected}\n\n本任务上次进度：\n本次进度")
            );
            svc.change(id, 2, Submit("正式成果".into())).await.unwrap();
            assert!(db.next_job(agent).await.unwrap().is_none());
            assert!(db.checkpoint(&resumed, &step).await.is_err());
            lead.change(id, 3, Approve).await.unwrap();
            db.enqueue(emp, Work::Reflect(id)).await.unwrap();
            let reflection = db.next_job(agent).await.unwrap().unwrap();
            assert!(reflection.prompt.contains("正式成果"));
            assert!(!reflection.prompt.contains("会议私有备注"));
        }
        lead.change(root.id, 3, Submit("合并".into()))
            .await
            .unwrap();
    }
    with_db(check).await;
}
