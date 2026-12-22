use super::{
    employees::{profile, setup},
    with_db, Database, StoreError,
};
use ai_company_application::{
    organization::Assignment,
    runtime::{Outcome, RuntimeStore, Step, Work},
};

#[tokio::test]
async fn opening_passes_all_prior_speeches_in_order() {
    use ai_company_application::{
        context::{Fragment, Requirement, Source, TaskBrief},
        task::{Proposal, TaskService, TaskStore},
    };
    use ai_company_domain::{task::Participant::Human, HumanId};
    use serde_json::Value;
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let hire = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (_, a) = org.hire(profile("算法"), hire).await.unwrap();
        let (_, b) = org.hire(profile("美术"), hire).await.unwrap();
        let source = Source::initial();
        let mut ids = vec![];
        for speaker in [a.snapshot().id, b.snapshot().id, boss] {
            let id = db
                .enqueue(
                    speaker,
                    Work::Opening {
                        summarize: speaker == boss,
                        source: source.id,
                        topic: "主持人原话",
                        discussion: "上一轮讨论",
                        prior_jobs: &ids,
                        materials: &[],
                    },
                )
                .await
                .unwrap();
            ids.push(id);
        }
        for (i, id) in ids.iter().enumerate() {
            let agents = db.ready_agents().await.unwrap();
            assert_eq!(agents.len(), 1);
            let job = db.next_job(agents[0]).await.unwrap().unwrap();
            assert_eq!(job.id, *id);
            let data: serde_json::Value = serde_json::from_str(&job.prompt).unwrap();
            assert_eq!(data["topic"], "主持人原话");
            assert_eq!(data["summarize"], i == 2);
            assert_eq!(data["prior"], "上一轮讨论");
            let history = data["speeches"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            assert_eq!(history.len(), i);
            for (n, item) in history.iter().enumerate() {
                assert_eq!(item["speech"], format!("发言{n}"));
                assert_eq!(item["speaker"], ["算法", "美术"][n]);
            }
            db.checkpoint(
                &job,
                &Step {
                    outcome: Outcome::Done,
                    progress: format!("发言{i}"),
                    input_tokens: 1,
                    output_tokens: 1,
                },
            )
            .await
            .unwrap();
        }
        let owner = Human(HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        ));
        db.publish_requirement(
            owner,
            source.clone(),
            Requirement {
                content: "原文".into(),
                fragments: vec![Fragment {
                    key: "a".into(),
                    text: "原文".into(),
                }],
            },
        )
        .await
        .unwrap();
        TaskService::new(db, owner)
            .propose_delivery(
                None,
                Proposal {
                    parent: None,
                    candidate: boss,
                    objective: "项目目标".into(),
                    criteria: "验收".into(),
                    dependencies: vec![],
                },
                Some(TaskBrief {
                    source: Some(source),
                    refs: vec!["a".into()],
                    outputs: vec!["report".into()],
                    checks: vec![],
                    spec_refs: vec![],
                }),
                true,
            )
            .await
            .unwrap();
        db.advance_deliveries().await.unwrap();
        db.advance_deliveries().await.unwrap();
        let lead = db.ready_agents().await.unwrap()[0];
        let plan = db.next_job(lead).await.unwrap().unwrap();
        assert_eq!(plan.purpose, "plan");
        assert_eq!(
            serde_json::from_str::<Value>(&plan.prompt).unwrap()["minutes"],
            "发言2"
        );
        // An old chair turn and a queued transcript must not acquire trust on upgrade.
        sqlx::query("UPDATE runtime_jobs SET prompt=(prompt::jsonb - 'planning_summary_scope')::text WHERE id=$1")
            .bind(ids[2]).execute(db.pool()).await.unwrap();
        sqlx::query("UPDATE runtime_jobs SET prompt=jsonb_set(prompt::jsonb,'{minutes}',to_jsonb('旧纪要'::text))::text WHERE id=$1")
            .bind(plan.id).execute(db.pool()).await.unwrap();
        let reloaded = db.next_job(lead).await.unwrap().unwrap();
        assert!(serde_json::from_str::<Value>(&reloaded.prompt).unwrap()["minutes"].is_null());
        assert!(!reloaded.prompt.contains("旧纪要"));
    }
    with_db(check).await;
}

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
        assert_eq!(db.git_output_scope(&work).await.unwrap(), None);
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
            lead.change(id, 3, Approve(None)).await.unwrap();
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
        db.checkpoint(&first, &plan(json!({"vacancy":{"role_title":"算法工程师","responsibilities":"独立求解","skills_required":"证明","reason":"团队缺人"}})))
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
        let fields: (String,String,String) = sqlx::query_as("SELECT responsibilities,skills_required,reason FROM hiring_requests WHERE related_task_id=$1")
            .bind(main.id.into_uuid()).fetch_one(db.pool()).await.unwrap();
        assert_eq!(
            fields,
            ("独立求解".into(), "证明".into(), "团队缺人".into())
        );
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
            "content":"画鹈鹕骑车。计算糖果，苹果 7、桃子 9。由上级决定整合办法。会议私有备注。",
            "fragments":[{"key":"scene","text":"画鹈鹕骑车。"},{"key":"math","text":"计算糖果，苹果 7、桃子 9。"},{"key":"final","text":"由上级决定整合办法。"}]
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
                    refs: vec!["math".into(), "scene".into(), "final".into()],
                    outputs: vec!["成品".into()],
                    checks: vec![],
                    spec_refs: vec![],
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
        let mut scene = split(art, "scene", "创作插画", "result.svg");
        scene.as_object_mut().unwrap().remove("criteria");
        scene["brief"]["checks"] = json!(["保留原稿", "由上级决定色彩"]);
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
        let mut unauthorized = calc.clone();
        unauthorized["brief"]["refs"] = json!(["unavailable"]);
        assert_eq!(run(json!([scene, unauthorized])).await, "failed");
        let mut conflict = calc.clone();
        conflict["depends_on"] = json!([1]);
        assert_eq!(run(json!([scene, conflict])).await, "failed");
        assert_eq!(lead.tasks().await.unwrap().len(), 1);
        assert_eq!(run(json!([scene, calc])).await, "done");
        for (emp, agent, expected) in [
            (
                art,
                art_agent.id,
                "创作插画\n\n画鹈鹕骑车。\n\n交付要求：result.svg\n\n补充说明：保留原稿\n\n补充说明：由上级决定色彩",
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
            lead.change(id, 3, Approve(None)).await.unwrap();
            db.enqueue(emp, Work::Reflect(id)).await.unwrap();
            let reflection = db.next_job(agent).await.unwrap().unwrap();
            assert!(reflection.prompt.contains("正式成果"));
            assert!(!reflection.prompt.contains("会议私有备注"));
        }
        let parent = db
            .task_brief(Employee(boss), root.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parent.inputs.len(), 3);
        assert_eq!(parent.inputs[2].key, "final");
        lead.change(root.id, 3, Submit("合并".into()))
            .await
            .unwrap();
    }
    with_db(check).await;
}

#[tokio::test]
async fn staffing_and_delivery_events() {
    use ai_company_application::{
        context::{Requirement, Source, TaskBrief},
        delivery::{Binding, DeliveryStore},
        employee::{HiringRequestStatus, HiringRequestStore},
        message::MessageService,
        task::{Proposal, TaskService, TaskStore},
    };
    use ai_company_domain::{
        task::{Action, Participant::*},
        HumanId,
    };
    use serde_json::json;
    async fn check(db: &Database) {
        let (org, root, ceo) = setup(db).await;
        let dept = org
            .create_department(root.department_id, "设计", "")
            .await
            .unwrap();
        let (lead, manager) = org
            .hire(
                profile("负责人"),
                Assignment {
                    department_id: dept.id,
                    manager_id: Some(ceo),
                    ..root
                },
            )
            .await
            .unwrap();
        let manager = manager.snapshot().id;
        org.set_department_leader(dept.id, 1, Some(manager))
            .await
            .unwrap();
        let (_, math) = org
            .hire(
                profile("算法"),
                Assignment {
                    manager_id: Some(ceo),
                    ..root
                },
            )
            .await
            .unwrap();
        let math = math.snapshot().id;
        let human = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let source = Source::initial();
        let doc:Requirement=serde_json::from_value(json!({"content":"画一张图，喊出“数学私有题面”的结果数值",
            "fragments":[{"key":"scene","text":"画一张图，喊出"},{"key":"math","text":"数学私有题面"},{"key":"result","text":"的结果数值"}]})).unwrap();
        db.publish_requirement(Human(human), source.clone(), doc)
            .await
            .unwrap();
        let owner = TaskService::new(db, Human(human));
        let propose = |candidate, objective: &str| Proposal {
            parent: None,
            candidate,
            objective: objective.into(),
            criteria: "按原文交付".into(),
            dependencies: vec![],
        };
        let brief = |refs: Vec<&str>, output: &str| {
            Some(TaskBrief {
                source: Some(source.clone()),
                refs: refs.into_iter().map(str::to_owned).collect(),
                outputs: vec![output.into()],
                checks: vec![],
                spec_refs: vec![],
            })
        };
        let upstream = owner
            .propose_brief(None, propose(math, "计算"), brief(vec!["math"], "answer"))
            .await
            .unwrap()
            .id;
        let art = owner
            .propose_delivery(
                None,
                propose(manager, "原创插画"),
                brief(vec!["scene", "result"], "work.svg"),
                true,
            )
            .await
            .unwrap()
            .id;
        db.bind_input(
            Human(human),
            art,
            Binding {
                expected: 1,
                source: upstream.into_uuid(),
                output: "answer".into(),
                input: "number".into(),
                kind: "integer".into(),
                required_at: "integrate".into(),
            },
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO task_dependencies(task_id,prerequisite) VALUES($1,$2)")
            .bind(art.into_uuid())
            .bind(upstream.into_uuid())
            .execute(db.pool())
            .await
            .unwrap();
        let tick = || async { db.advance_deliveries().await.unwrap() };
        let done = |progress: serde_json::Value| Step {
            outcome: Outcome::Done,
            progress: progress.to_string(),
            input_tokens: 1,
            output_tokens: 1,
        };
        tick().await;
        tick().await;
        let plan = db.next_job(lead.id).await.unwrap().unwrap();
        assert_eq!(plan.purpose, "plan");
        assert!(!plan.prompt.contains("数学私有题面"));
        assert!(db.enqueue(manager, Work::Execute(art)).await.is_err());
        db.checkpoint(
            &plan,
            &done(json!({"packages":[{"owner":{"vacancy":"设计师"}}]})),
        )
        .await
        .unwrap();
        let request = sqlx::query_scalar("SELECT id FROM hiring_requests WHERE related_task_id=$1")
            .bind(art.into_uuid())
            .fetch_one(db.pool())
            .await
            .unwrap();
        let (worker, hire) = org
            .hire(
                profile("专员"),
                Assignment {
                    department_id: dept.id,
                    manager_id: Some(manager),
                    ..root
                },
            )
            .await
            .unwrap();
        let emp = hire.snapshot().id;
        tick().await;
        assert!(db.ready_agents().await.unwrap().is_empty());
        db.resolve_hiring_request(human, request, 1, HiringRequestStatus::Fulfilled)
            .await
            .unwrap();
        tick().await;
        assert_eq!(db.ready_agents().await.unwrap(), vec![worker.id]);
        assert!(db.next_job(lead.id).await.unwrap().is_none());
        for agent in [worker.id, lead.id] {
            let job = db.next_job(agent).await.unwrap().unwrap();
            assert_eq!(job.purpose, "kickoff");
            let meeting: serde_json::Value = serde_json::from_str(&job.prompt).unwrap();
            assert_eq!(meeting["deliverables"][0], "work.svg");
            assert_eq!(meeting["summarize"], agent == lead.id);
            if agent == lead.id {
                assert_eq!(meeting["speeches"][0]["speech"], "建议先画插画，整合时填数");
            } else {
                assert!(meeting.get("speeches").is_none());
                assert!(meeting.get("direct_reports").is_none());
            }
            let mut speech = done(json!(null));
            speech.progress = if agent == lead.id {
                "总结：先画插画，整合时填数"
            } else {
                "建议先画插画，整合时填数"
            }
            .into();
            db.checkpoint(&job, &speech).await.unwrap();
        }
        tick().await;
        tick().await;
        let plan = db.next_job(lead.id).await.unwrap().unwrap();
        let released: bool = sqlx::query_scalar(
            "SELECT ends_at<=now() AND NOT cancelled FROM meetings WHERE task_id=$1",
        )
        .bind(art.into_uuid())
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert!(released);
        let context: serde_json::Value = serde_json::from_str(&plan.prompt).unwrap();
        assert_eq!(context["minutes"], "总结：先画插画，整合时填数");
        assert!(!plan.prompt.contains("建议先画插画"));
        assert!(plan.prompt.contains(&emp.to_string()));
        db.checkpoint(&plan,&done(json!({"follow_up":{"title":"跟进工作","wake_on":"progress"},"packages":[{"owner":{"report":emp.into_uuid()},"objective":"禁止改构图","criteria":"固定图元数量"}]}))).await.unwrap();
        tick().await;
        tick().await;
        let job = db.next_job(worker.id).await.unwrap().unwrap();
        let (first, second) = tokio::join!(db.advance_plans(), db.advance_plans());
        first.unwrap();
        second.unwrap();
        let checkin = db.next_job(lead.id).await.unwrap().unwrap();
        assert_eq!(checkin.purpose, "agenda");
        assert!(checkin.prompt.contains("跟进工作") && checkin.prompt.contains("working"));
        assert!(!checkin.prompt.contains("数学私有题面"));
        let mut follow = done(
            json!({"action":"schedule","plan":{"title":"下次检查","after_minutes":30},"progress":"已查看状态"}),
        );
        follow.outcome = Outcome::Coordinate;
        db.checkpoint(&checkin, &follow).await.unwrap();
        assert!(db.checkpoint(&checkin, &follow).await.is_err());
        db.advance_plans().await.unwrap();
        assert!(db.next_job(lead.id).await.unwrap().is_none());
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM employee_plans WHERE employment_id=$1 AND closed_at IS NULL"
            )
            .bind(manager.into_uuid())
            .fetch_one(db.pool())
            .await
            .unwrap(),
            1
        );
        assert!(job.prompt.contains("的结果数值") && job.prompt.contains("{{number}}"));
        assert!(
            !job.prompt.contains("禁止改构图")
                && !job.prompt.contains("固定图元")
                && !job.prompt.contains("数学私有题面")
        );
        MessageService::new(db, manager)
            .send(emp, uuid::Uuid::new_v4(), "普通消息")
            .await
            .unwrap();
        tick().await;
        assert_eq!(db.next_job(worker.id).await.unwrap().unwrap().id, job.id);
        db.checkpoint(
            &job,
            &done(json!({"action":"block","progress":"缺少必要信息"})),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let blocked = db.next_job(lead.id).await.unwrap().unwrap();
        assert_eq!(blocked.purpose, "unblock");
        assert!(blocked.prompt.contains("缺少必要信息"));
        db.checkpoint(
            &blocked,
            &done(json!({"action":"resolve","progress":"已确认条件"})),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let job = db.next_job(worker.id).await.unwrap().unwrap();
        assert!(job.prompt.contains("已确认条件"));
        let draft = "<svg><text>{{number}}!</text></svg>";
        db.checkpoint(
            &job,
            &done(json!({"progress":"已完成","outputs":{"work.svg":draft}})),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let review = db.next_job(lead.id).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        db.checkpoint(
            &review,
            &done(json!({"action":"approve","progress":"通过"})),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        assert!(db.ready_agents().await.unwrap().is_empty());
        assert!(db.submission(Human(human), art, None).await.is_err());
        let solver = TaskService::new(db, Employee(math));
        solver.change(upstream, 1, Action::Accept).await.unwrap();
        solver
            .submit(
                upstream,
                2,
                "证明".into(),
                [("answer".into(), json!(37))].into(),
            )
            .await
            .unwrap();
        owner
            .change(upstream, 3, Action::Approve(None))
            .await
            .unwrap();
        tick().await;
        tick().await;
        let final_copy = db.submission(Human(human), art, None).await.unwrap();
        assert_eq!(
            final_copy["outputs"]["work.svg"],
            "<svg><text>37!</text></svg>"
        );
        assert!(db.ready_agents().await.unwrap().is_empty());
        let child = TaskService::new(db, Employee(emp)).tasks().await.unwrap()[0].id;
        assert_eq!(
            db.submission(Employee(emp), child, None).await.unwrap()["outputs"]["work.svg"],
            draft
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn reference_contracts_tiered_brief_and_bounded_rework_context() {
    use ai_company_application::{
        context::{BriefRef, Criterion, Level, Origin, Requirement, Source, TaskBrief},
        delivery::{Binding, DeliveryStore},
        task::{Proposal, TaskService, TaskStore},
    };
    use ai_company_domain::{
        task::{Action, Participant::*},
        HumanId,
    };
    use serde_json::json;

    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let hire = Assignment {
            manager_id: Some(boss),
            ..root
        };
        // This test uses synthetic references to exercise the binding protocol.
        struct Fixture;
        impl ai_company_application::delivery::OutputStore for Fixture {
            fn freeze(
                &self,
                _: Option<uuid::Uuid>,
                _: &serde_json::Value,
                v: &serde_json::Value,
            ) -> Option<serde_json::Value> {
                Some(v.clone())
            }
        }
        let configured = db.clone().with_output_store(std::sync::Arc::new(Fixture));
        let db = &configured;
        let (art_agent, a) = org.hire(profile("美术"), hire).await.unwrap();
        let (dev_agent, d) = org.hire(profile("程序"), hire).await.unwrap();
        let (art_emp, dev_emp) = (a.snapshot().id, d.snapshot().id);
        let human = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let source = Source::initial();
        let doc: Requirement = serde_json::from_value(json!({
            "content": "产出完整二进制资产包。集成并运行关卡逻辑。",
            "fragments": [
                {"key": "assets", "text": "产出完整二进制资产包。"},
                {"key": "gameplay", "text": "集成并运行关卡逻辑。"}
            ]
        }))
        .unwrap();
        db.publish_requirement(Human(human), source.clone(), doc)
            .await
            .unwrap();

        let owner = TaskService::new(db, Human(human));
        let lead = TaskService::new(db, Employee(boss));

        // Tiered engineering brief: >2048 chars across structured outputs + checks + spec_refs,
        // while core summary (objective + criteria) stays concise <= 2048 chars.
        let mut root_outputs = vec![
            "asset_manifest".to_owned(),
            "hero_png".to_owned(),
            "asset_branch".to_owned(),
            "build_log".to_owned(),
        ];
        for i in 0..45 {
            root_outputs.push(format!(
                "reports/sections/section_{i:02}_collaboration_records.txt"
            ));
        }
        let checks: Vec<Criterion> = (0..15)
            .map(|i| Criterion {
                text: format!(
                    "工程验收检查 {i:02}：校验 SHA-256 一致性、无头导入通过且二进制资产无损坏"
                ),
                origin: Origin::Technical,
                level: Level::Required,
            })
            .collect();
        let sha = "c".repeat(64);
        let spec_refs = vec![
            BriefRef {
                kind: "manifest".into(),
                id: "mf_0123456789abcdef01234567".into(),
                label: Some("基线工程骨架".into()),
                sha256: Some(sha.clone()),
            },
            BriefRef {
                kind: "git_ref".into(),
                id: "main".into(),
                label: Some("主干基线".into()),
                sha256: None,
            },
        ];

        let root_task = owner
            .propose_delivery(
                None,
                Proposal {
                    parent: None,
                    candidate: boss,
                    objective: "完成大工程二进制资产与玩法集成".into(),
                    criteria: "全部二进制制品与目录清单校验一致".into(),
                    dependencies: vec![],
                },
                Some(TaskBrief {
                    source: Some(source),
                    refs: vec!["assets".into(), "gameplay".into()],
                    outputs: root_outputs,
                    checks,
                    spec_refs: spec_refs.clone(),
                }),
                true,
            )
            .await
            .unwrap();
        lead.change(root_task.id, 1, Action::Accept).await.unwrap();
        lead.change(
            root_task.id,
            2,
            Action::RecordKickoff("确认引用契约与分支规范".into()),
        )
        .await
        .unwrap();

        // Subtask 1 (upstream): delivers manifest + artifact + git_ref + huge text output
        let sub_art = lead
            .propose_brief(
                None,
                Proposal {
                    parent: Some(root_task.id),
                    candidate: art_emp,
                    objective: "制作二进制资产与目录快照".into(),
                    criteria: "逐文件 SHA-256 校验一致".into(),
                    dependencies: vec![],
                },
                Some(TaskBrief {
                    source: None,
                    refs: vec!["assets".into()],
                    outputs: vec![
                        "asset_manifest".into(),
                        "hero_png".into(),
                        "asset_branch".into(),
                        "build_log".into(),
                    ],
                    checks: vec![],
                    spec_refs: spec_refs.clone(),
                }),
            )
            .await
            .unwrap();

        // Subtask 2 (downstream): binds artifact, manifest, AND git_ref at execute phase!
        let sub_dev = lead
            .propose_brief(
                None,
                Proposal {
                    parent: Some(root_task.id),
                    candidate: dev_emp,
                    objective: "接入上游二进制资产并完成关卡验证".into(),
                    criteria: "重新导入与运行通过".into(),
                    dependencies: vec![],
                },
                Some(TaskBrief {
                    source: None,
                    refs: vec!["gameplay".into()],
                    outputs: vec!["game_manifest".into()],
                    checks: vec![],
                    spec_refs,
                }),
            )
            .await
            .unwrap();

        db.bind_input(
            Employee(boss),
            sub_dev.id,
            Binding {
                expected: 1,
                source: sub_art.id.into_uuid(),
                output: "asset_manifest".into(),
                input: "upstream_manifest".into(),
                kind: "manifest".into(),
                required_at: "execute".into(),
            },
        )
        .await
        .unwrap();
        db.bind_input(
            Employee(boss),
            sub_dev.id,
            Binding {
                expected: 2,
                source: sub_art.id.into_uuid(),
                output: "hero_png".into(),
                input: "hero_texture".into(),
                kind: "artifact".into(),
                required_at: "execute".into(),
            },
        )
        .await
        .unwrap();
        db.bind_input(
            Employee(boss),
            sub_dev.id,
            Binding {
                expected: 3,
                source: sub_art.id.into_uuid(),
                output: "asset_branch".into(),
                input: "upstream_git".into(),
                kind: "git_ref".into(),
                required_at: "execute".into(),
            },
        )
        .await
        .unwrap();

        let art_svc = TaskService::new(db, Employee(art_emp));
        let dev_svc = TaskService::new(db, Employee(dev_emp));
        art_svc.change(sub_art.id, 1, Action::Accept).await.unwrap();
        dev_svc.change(sub_dev.id, 4, Action::Accept).await.unwrap();

        // Downstream cannot execute before upstream reference outputs are approved.
        assert!(db
            .enqueue(dev_emp, Work::Execute(sub_dev.id))
            .await
            .is_err());

        let mf_val = json!({
            "ref_type": "manifest",
            "manifest_id": "mf_aaaaaaaaaaaaaaaaaaaaaaaa",
            "root_sha256": sha,
            "file_count": 150,
            "total_bytes": 22_000_000,
            "binary_file_count": 12,
            "sample_paths": ["team.txt", "assets/hero.png", "assets/boss.glb"]
        });
        let art_val = json!({
            "ref_type": "artifact",
            "artifact_id": "art_bbbbbbbbbbbbbbbbbbbbbbbb",
            "path": "assets/hero.png",
            "size_bytes": 5_500_000,
            "sha256": sha,
            "media_type": "image/png"
        });
        let git_val = json!({
            "ref_type": "git_ref",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "branch": "feat/assets-v1",
            "repo": "repo"
        });
        let huge_log = "LOG_LINE_".repeat(30_000); // ~270 KiB text

        // Submit v1 with reference outputs + huge 270 KiB log
        art_svc
            .submit(
                sub_art.id,
                2,
                "资产初版提交".into(),
                [
                    ("asset_manifest".into(), mf_val.clone()),
                    ("hero_png".into(), art_val.clone()),
                    ("asset_branch".into(), git_val.clone()),
                    ("build_log".into(), json!(huge_log)),
                ]
                .into(),
            )
            .await
            .unwrap();

        // Reviewer returns the task -> rework execute prompt MUST use compact references,
        // NEVER inlining the 270 KiB log!
        lead.change(
            sub_art.id,
            3,
            Action::Return("贴图尺寸需调整并补充法线贴图".into()),
        )
        .await
        .unwrap();
        db.enqueue(art_emp, Work::Execute(sub_art.id))
            .await
            .unwrap();
        let rework_job = db.next_job(art_agent.id).await.unwrap().unwrap();
        assert!(
            rework_job.prompt.len() < 8192,
            "rework prompt must not overflow for large projects, got {} bytes",
            rework_job.prompt.len()
        );
        assert!(rework_job.prompt.contains("贴图尺寸需调整并补充法线贴图"));
        assert!(rework_job.prompt.contains("mf_aaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(rework_job.prompt.contains("art_bbbbbbbbbbbbbbbbbbbbbbbb"));
        assert!(rework_job.prompt.contains("feat/assets-v1"));
        assert!(rework_job.prompt.contains("submission_output"));
        assert!(!rework_job.prompt.contains(&"LOG_LINE_".repeat(100)));

        // Resubmit v2 and approve -> downstream task receives exact reference bindings!
        art_svc
            .submit(
                sub_art.id,
                4,
                "资产二版已整改".into(),
                [
                    ("asset_manifest".into(), mf_val.clone()),
                    ("hero_png".into(), art_val.clone()),
                    ("asset_branch".into(), git_val.clone()),
                    ("build_log".into(), json!("ok")),
                ]
                .into(),
            )
            .await
            .unwrap();
        lead.change(sub_art.id, 5, Action::Approve(None))
            .await
            .unwrap();

        db.enqueue(dev_emp, Work::Execute(sub_dev.id))
            .await
            .unwrap();
        let dev_job = db.next_job(dev_agent.id).await.unwrap().unwrap();
        let dev_prompt: serde_json::Value = serde_json::from_str(&dev_job.prompt).unwrap();
        assert_eq!(dev_prompt["resolved_inputs"]["upstream_manifest"], mf_val);
        assert_eq!(dev_prompt["resolved_inputs"]["hero_texture"], art_val);
        assert_eq!(dev_prompt["resolved_inputs"]["upstream_git"], git_val);
    }

    with_db(check).await;
}
