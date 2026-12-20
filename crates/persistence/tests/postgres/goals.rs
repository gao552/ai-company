use super::{
    employees::{profile, setup},
    with_db, Database,
};
use ai_company_application::{
    action,
    context::{Fragment, Requirement, Source, TaskBrief},
    organization::Assignment,
    project::{Iteration, NewProject, ProjectStore},
    runtime::{Job, Outcome, RuntimeStore, Step, Work},
    task::{Proposal, TaskService, TaskStore},
};
use ai_company_domain::{task::Participant::Human, HumanId};
use serde_json::{json, Value};

fn step(outcome: Outcome, progress: impl ToString) -> Step {
    Step {
        outcome,
        progress: progress.to_string(),
        input_tokens: 0,
        output_tokens: 0,
    }
}

fn lookup(job: &Job, source: Value) -> Step {
    let raw = json!({"action":"read_project_goal","source":source,"progress":"核对方向"});
    let (outcome, body) = action::decision(job, &raw.to_string()).unwrap();
    assert_eq!(outcome, Outcome::Coordinate);
    step(outcome, body)
}

#[tokio::test]
async fn project_goal_follows_the_issued_root_and_stays_with_its_lead() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (pm, lead) = org.hire(profile("负责人"), job).await.unwrap();
        let lead = lead.snapshot().id;
        let (worker, staff) = org.hire(profile("执行人"), job).await.unwrap();
        let staff = staff.snapshot().id;
        let source = Source::initial();
        let pid = source.id;
        db.create_project(
            owner,
            NewProject {
                id: pid,
                name: "短片".into(),
                lead: lead.into_uuid(),
                members: vec![staff.into_uuid()],
            },
        )
        .await
        .unwrap();

        for (project, topic) in [
            (uuid::Uuid::new_v4(), "其他项目"),
            (pid, "最初的议题"),
            (pid, "第二轮补充"),
        ] {
            db.enqueue(
                lead,
                Work::Opening {
                    source: project,
                    topic,
                    discussion: "其他人的发言",
                    prior_jobs: &[],
                    materials: &[],
                    summarize: true,
                },
            )
            .await
            .unwrap();
            let opening = db.next_job(pm.id).await.unwrap().unwrap();
            assert!(!action::available(&opening).contains(&"read_project_goal"));
            db.checkpoint(&opening, &step(Outcome::Done, "会议总结"))
                .await
                .unwrap();
        }
        let requirement = |text: &str| Requirement {
            content: format!("{text}。未授权的段落"),
            fragments: vec![
                Fragment {
                    key: "a".into(),
                    text: text.into(),
                },
                Fragment {
                    key: "b".into(),
                    text: "未授权的段落".into(),
                },
            ],
        };
        let brief = |source| TaskBrief {
            source,
            refs: vec!["a".into()],
            outputs: vec!["result".into()],
            checks: vec![],
            spec_refs: vec![],
        };
        db.publish_requirement(Human(owner), source.clone(), requirement("首版原文"))
            .await
            .unwrap();
        let task = TaskService::new(db, Human(owner))
            .propose_delivery(
                None,
                Proposal {
                    candidate: lead,
                    parent: None,
                    objective: "初始目标".into(),
                    criteria: "讲清故事".into(),
                    dependencies: vec![],
                },
                Some(brief(Some(source))),
                true,
            )
            .await
            .unwrap();
        let tick = || async { db.advance_deliveries().await.unwrap() };
        tick().await;
        tick().await;
        for agent in [worker.id, pm.id] {
            tick().await;
            let opening = db.next_job(agent).await.unwrap().unwrap();
            db.checkpoint(&opening, &step(Outcome::Done, "讨论"))
                .await
                .unwrap();
        }
        tick().await;
        let plan = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(
            plan.coordination.as_ref().unwrap()["project"]["goal"]["revision"],
            1
        );
        db.checkpoint(&plan, &lookup(&plan, json!("opening")))
            .await
            .unwrap();
        let plan = db.next_job(pm.id).await.unwrap().unwrap();
        assert!(plan.progress.contains("最初的议题"));
        for hidden in ["其他项目", "其他人的发言", "第二轮补充", "会议总结"] {
            assert!(!plan.progress.contains(hidden));
        }
        let assign = json!({"packages":[{"owner":{"report":staff.into_uuid()},"objective":"制作道具",
            "criteria":"轮廓清晰","brief":{"outputs":["result"]}}]});
        db.checkpoint(&plan, &step(Outcome::Done, assign))
            .await
            .unwrap();
        tick().await;
        tick().await;
        let work = db.next_job(worker.id).await.unwrap().unwrap();
        assert!(!work.prompt.contains("首版原文"));
        assert!(work.coordination.as_ref().unwrap()["project"]
            .get("goal")
            .is_none());
        assert!(!action::available(&work).contains(&"read_project_goal"));
        // Even bypassing the command menu cannot widen an employee's assignment.
        assert!(db
            .checkpoint(&work, &lookup(&plan, json!("original")))
            .await
            .is_err());
        db.checkpoint(
            &work,
            &step(
                Outcome::Done,
                json!({"progress":"完成","outputs":{"result":"道具"}}),
            ),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let review = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        assert_eq!(
            review.coordination.as_ref().unwrap()["project"]["goal"]["objective"],
            "初始目标"
        );
        let root = task.id.into_uuid();
        let expected = sqlx::query_scalar("SELECT version FROM tasks WHERE id=$1")
            .bind(root)
            .fetch_one(db.pool())
            .await
            .unwrap();
        db.iteration(
            Human(owner),
            pid,
            Iteration::Revision {
                root,
                expected,
                reason: "澄清受众".into(),
                objective: "调整后的目标".into(),
                criteria: "首次观看也能理解".into(),
                requirement: requirement("第二版原文"),
                brief: brief(None),
            },
        )
        .await
        .unwrap();
        db.publish_requirement(
            Human(owner),
            Source {
                id: pid,
                version: 3,
            },
            requirement("未下发草稿"),
        )
        .await
        .unwrap();
        for (source, expected) in [
            (json!("original"), "首版原文"),
            (json!({"revision":2}), "第二版原文"),
            (json!({"revision":3}), "未找到"),
            (json!("current"), "第二版原文"),
        ] {
            let review = db.next_job(pm.id).await.unwrap().unwrap();
            let goal = &review.coordination.as_ref().unwrap()["project"]["goal"];
            assert_eq!(goal["revision"], 2);
            assert_eq!(goal["change_reason"], "澄清受众");
            assert_eq!(goal["objective"], "调整后的目标");
            assert_eq!(goal["stage"], root.to_string());
            db.checkpoint(&review, &lookup(&review, source))
                .await
                .unwrap();
            let resumed = db.next_job(pm.id).await.unwrap().unwrap();
            assert_eq!(resumed.id, review.id);
            assert!(resumed.progress.contains(expected), "{}", resumed.progress);
            assert!(!resumed.progress.contains("未授权的段落"));
            assert!(!resumed.progress.contains("未下发草稿"));
            assert_eq!(resumed.prompt, review.prompt);
        }
        let review = db.next_job(pm.id).await.unwrap().unwrap();
        db.checkpoint(
            &review,
            &step(
                Outcome::Done,
                json!({"action":"approve","progress":"局部合格"}),
            ),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let integrate = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(integrate.purpose, "integrate");
        assert!(action::available(&integrate).contains(&"read_project_goal"));
        assert_eq!(
            integrate.coordination.as_ref().unwrap()["project"]["goal"]["revision"],
            2
        );
    }
    with_db(check).await;
}
