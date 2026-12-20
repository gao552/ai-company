use super::{
    employees::{profile, setup},
    with_db, Database,
};
use ai_company_application::{
    context::{Fragment, Requirement, Source, TaskBrief},
    organization::Assignment,
    project::{NewProject, Operation, ProjectStore},
    runtime::{Outcome, RuntimeStore, Step},
    task::{Proposal, TaskService, TaskStore},
};
use ai_company_domain::{task::Participant::Human, HumanId};
use serde_json::{json, Value};
use uuid::Uuid;

#[tokio::test]
async fn policy_wakes_only_the_current_reviewer_and_never_resolves_work() {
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
        let (pm, manager) = org.hire(profile("负责人"), job).await.unwrap();
        let manager = manager.snapshot().id;
        let (staff, employee) = org.hire(profile("执行人"), job).await.unwrap();
        let employee = employee.snapshot().id;
        let source = Source::initial();
        let pid = source.id;
        db.create_project(
            owner,
            NewProject {
                id: pid,
                name: "项目".into(),
                lead: manager.into_uuid(),
                members: vec![employee.into_uuid()],
            },
        )
        .await
        .unwrap();
        let publish = |expected, notice: &str| {
            Some(Operation::PublishPolicy {
                expected,
                notice: notice.into(),
                approvals: [("采购".into(), "授权负责人".into())].into_iter().collect(),
            })
        };
        assert!(db
            .operations(HumanId::from_uuid(Uuid::new_v4()), pid, publish(0, "无权"))
            .await
            .is_err());
        assert!(db.operations(owner, pid, publish(0, " ")).await.is_err());
        let result = db
            .operations(owner, pid, publish(0, "第一版"))
            .await
            .unwrap();
        assert_eq!(result["policy"]["revision"], 1);
        assert!(db.operations(owner, pid, publish(0, "覆盖")).await.is_err());
        assert!(db
            .operations(owner, pid, publish(1, "第一版"))
            .await
            .is_err());
        db.publish_requirement(
            Human(owner),
            source.clone(),
            Requirement {
                content: "两项".into(),
                fragments: vec![Fragment {
                    key: "a".into(),
                    text: "两项".into(),
                }],
            },
        )
        .await
        .unwrap();
        TaskService::new(db, Human(owner))
            .propose_delivery(
                None,
                Proposal {
                    candidate: manager,
                    parent: None,
                    objective: "项目".into(),
                    criteria: "完成".into(),
                    dependencies: vec![],
                },
                Some(TaskBrief {
                    source: Some(source),
                    refs: vec!["a".into()],
                    outputs: vec!["result".into()],
                    checks: vec![],
                    spec_refs: vec![],
                }),
                true,
            )
            .await
            .unwrap();
        let tick = || async { db.advance_deliveries().await.unwrap() };
        let step = |outcome, progress: Value| Step {
            outcome,
            progress: progress.to_string(),
            input_tokens: 0,
            output_tokens: 0,
        };
        tick().await;
        tick().await;
        for agent in [staff.id, pm.id] {
            tick().await;
            let j = db.next_job(agent).await.unwrap().unwrap();
            db.checkpoint(&j, &step(Outcome::Done, json!("讨论")))
                .await
                .unwrap();
        }
        tick().await;
        let plan = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(
            plan.coordination.as_ref().unwrap()["project"]["policy"]["notice"],
            "第一版"
        );
        let assign = json!({"packages":[{"owner":{"report":employee.into_uuid()}}]});
        db.checkpoint(&plan, &step(Outcome::Done, assign))
            .await
            .unwrap();
        tick().await;
        tick().await;
        let work = db.next_job(staff.id).await.unwrap().unwrap();
        assert_eq!(work.purpose, "execute");
        db.checkpoint(
            &work,
            &step(
                Outcome::Done,
                json!({"action":"block","progress":"没有输入"}),
            ),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let reviewer = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(reviewer.purpose, "unblock");
        let configure = |expected, paused| {
            Some(Operation::Configure {
                expected,
                paused,
                slots: Some(8),
                idle_minutes: 30,
                token_limit: None,
            })
        };
        db.operations(owner, pid, configure(0, true)).await.unwrap();
        // The condition changes between dispatch and the reviewer's response.
        db.operations(owner, pid, publish(1, "第二版"))
            .await
            .unwrap();
        db.checkpoint(&reviewer, &step(Outcome::Wait, json!("待核对")))
            .await
            .unwrap();
        tick().await;
        assert!(db.next_job(pm.id).await.unwrap().is_none());
        db.operations(owner, pid, configure(1, false))
            .await
            .unwrap();
        tick().await;
        tick().await;
        let recheck = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(recheck.id, reviewer.id);
        assert_eq!(recheck.steps, reviewer.steps + 1);
        assert_eq!(
            recheck.coordination.as_ref().unwrap()["project"]["policy"]["notice"],
            "第二版"
        );
        assert!(db.next_job(staff.id).await.unwrap().is_none());
        db.checkpoint(&recheck, &step(Outcome::Wait, json!("仍缺输入")))
            .await
            .unwrap();
        tick().await;
        tick().await;
        assert!(db.next_job(pm.id).await.unwrap().is_none());
        let state = db.operations(owner, pid, None).await.unwrap();
        assert!(state["waits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["kind"] == "blocked"));
        db.operations(owner, pid, publish(2, "第三版"))
            .await
            .unwrap();
        tick().await;
        let last = db.next_job(pm.id).await.unwrap().unwrap();
        db.checkpoint(
            &last,
            &step(
                Outcome::Done,
                json!({"action":"resolve","progress":"本人确认已核对"}),
            ),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let resumed = db.next_job(staff.id).await.unwrap().unwrap();
        assert!(resumed.prompt.contains("本人确认已核对"));
        assert_eq!(
            resumed.coordination.as_ref().unwrap()["project"]["policy"]["revision"],
            3
        );
        let mark = br#"{"execution_epoch":"current"}"#;
        db.checkpoint_session(
            &resumed,
            &step(
                Outcome::Done,
                json!({"progress":"完成","outputs":{"result":"内容"}}),
            ),
            Some(mark),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let review = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        // Synthetic frozen reference for testing selection, never read as an actual file.
        let frozen = json!({"result":{"ref_type":"manifest","manifest_id":"mf_test"}});
        sqlx::query("UPDATE task_submissions SET snapshots=$1 WHERE task_id=(SELECT task_id FROM runtime_jobs WHERE id=$2)")
          .bind(&frozen).bind(resumed.id).execute(db.pool()).await.unwrap();
        assert_eq!(
            db.rework_inputs(&review, "current").await.unwrap(),
            json!({})
        );
        db.checkpoint(
            &review,
            &step(
                Outcome::Done,
                json!({"action":"return","progress":"请补充"}),
            ),
        )
        .await
        .unwrap();
        tick().await;
        tick().await;
        let mut redo = db.next_job(staff.id).await.unwrap().unwrap();
        assert_eq!(db.rework_inputs(&redo, "current").await.unwrap(), frozen);
        assert_eq!(db.rework_inputs(&redo, "old").await.unwrap(), json!({}));
        redo.employment = manager;
        assert_eq!(db.rework_inputs(&redo, "current").await.unwrap(), json!({}));
        redo.employment = employee;
        redo.steps += 1;
        assert_eq!(db.rework_inputs(&redo, "current").await.unwrap(), json!({}));
    }
    with_db(check).await;
}
