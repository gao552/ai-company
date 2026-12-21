use super::{
    employees::{profile, setup},
    with_db, Database,
};
use ai_company_application::{
    action,
    context::{Fragment, Requirement, Source, TaskBrief},
    delivery::{Binding, DeliveryStore},
    organization::Assignment,
    runtime::{Job, Outcome, RuntimeStore, Step},
    task::{Proposal, TaskService, TaskStore},
};
use ai_company_domain::{
    identity::TaskId,
    task::{
        Action,
        Participant::{Employee, Human},
    },
    AgentId, EmploymentId, HumanId,
};
use serde_json::{json, Value};

pub(super) struct Fixture {
    pub lead: AgentId,
    pub worker: AgentId,
    pub staff: EmploymentId,
    pub owner: HumanId,
    pub publisher: EmploymentId,
    pub parent: TaskId,
    pub upstream: TaskId,
    pub plan: Job,
}

fn done(progress: impl ToString) -> Step {
    Step {
        outcome: Outcome::Done,
        progress: progress.to_string(),
        input_tokens: 0,
        output_tokens: 0,
    }
}

pub(super) async fn fixture(db: &Database) -> Fixture {
    let (org, root, boss) = setup(db).await;
    let assignment = Assignment {
        manager_id: Some(boss),
        ..root
    };
    let (lead, manager) = org.hire(profile("声音总监"), assignment).await.unwrap();
    let manager = manager.snapshot().id;
    let (_, publisher) = org.hire(profile("预演设计师"), assignment).await.unwrap();
    let publisher = publisher.snapshot().id;
    let (worker, staff) = org
        .hire(
            profile("混音师"),
            Assignment {
                manager_id: Some(manager),
                ..root
            },
        )
        .await
        .unwrap();
    let staff = staff.snapshot().id;
    let owner = HumanId::from_uuid(
        sqlx::query_scalar("SELECT owner_id FROM companies")
            .fetch_one(db.pool())
            .await
            .unwrap(),
    );
    let source = Source::initial();
    db.publish_requirement(
        Human(owner),
        source.clone(),
        Requirement {
            content: "制作短片".into(),
            fragments: vec![Fragment {
                key: "scene".into(),
                text: "制作短片".into(),
            }],
        },
    )
    .await
    .unwrap();
    let tasks = TaskService::new(db, Human(owner));
    let proposal = |candidate, objective: &str| Proposal {
        parent: None,
        candidate,
        objective: objective.into(),
        criteria: "核对时间点".into(),
        dependencies: vec![],
    };
    let brief = |output: &str| {
        Some(TaskBrief {
            source: Some(source.clone()),
            refs: vec!["scene".into()],
            outputs: vec![output.into()],
            checks: vec![],
            spec_refs: vec![],
        })
    };
    let upstream = tasks
        .propose_brief(None, proposal(publisher, "预演"), brief("movie"))
        .await
        .unwrap()
        .id;
    let parent = tasks
        .propose_delivery(None, proposal(manager, "声音设计"), brief("result"), true)
        .await
        .unwrap()
        .id;
    db.bind_input(
        Human(owner),
        parent,
        Binding {
            expected: 1,
            source: upstream.into_uuid(),
            output: "movie".into(),
            input: "animatic".into(),
            kind: "text".into(),
            required_at: "execute".into(),
        },
    )
    .await
    .unwrap();
    for _ in 0..10 {
        db.advance_deliveries().await.unwrap();
        for agent in db.ready_agents().await.unwrap() {
            let job = db.next_job(agent).await.unwrap().unwrap();
            if job.purpose == "plan" {
                assert_eq!(job.employment, manager);
                return Fixture {
                    lead: lead.id,
                    worker: worker.id,
                    staff,
                    owner,
                    publisher,
                    parent,
                    upstream,
                    plan: job,
                };
            }
            assert_eq!(job.purpose, "kickoff");
            db.checkpoint(&job, &done("讨论初混")).await.unwrap();
        }
    }
    panic!("未进入声音部门分工");
}

pub(super) async fn approve_source(db: &Database, f: &Fixture) {
    let publisher = TaskService::new(db, Employee(f.publisher));
    let accepted = publisher
        .change(f.upstream, 1, Action::Accept)
        .await
        .unwrap();
    let submitted = publisher
        .submit(
            f.upstream,
            accepted.version,
            "已复核".into(),
            [("movie".to_owned(), json!("定版第42帧"))].into(),
        )
        .await
        .unwrap();
    TaskService::new(db, Human(f.owner))
        .change(f.upstream, submitted.version, Action::Approve(None))
        .await
        .unwrap();
}

pub(super) async fn delegate(db: &Database, f: &Fixture, forward_inputs: Value) {
    let mut package = json!({"owner":{"report":f.staff.into_uuid()},"objective":"制作初混",
        "criteria":"核对动作帧","brief":{"outputs":["mix"]}});
    if forward_inputs != json!([]) {
        package["forward_inputs"] = forward_inputs;
    }
    db.checkpoint(&f.plan, &done(json!({"packages":[package]})))
        .await
        .unwrap();
    db.advance_deliveries().await.unwrap();
    db.advance_deliveries().await.unwrap();
}

async fn act(db: &Database, job: &Job, command: Value) {
    let (outcome, progress) = action::decision(job, &command.to_string()).unwrap();
    db.checkpoint(
        job,
        &Step {
            outcome,
            ..done(progress)
        },
    )
    .await
    .unwrap();
}

fn handoff(job: &Job) -> &Value {
    &job.coordination.as_ref().unwrap()["handoff"]
}

#[tokio::test]
async fn a_reminder_acknowledges_only_requests_the_manager_has_seen() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        delegate(db, &f, json!([])).await;
        let ask = async |request: &str| {
            let work = db.next_job(f.worker).await.unwrap().unwrap();
            act(
                db,
                &work,
                json!({"action":"request_input","request":request,"progress":"整理素材"}),
            )
            .await;
        };
        ask("需要预演").await;
        ask("需要预演").await;
        db.advance_plans().await.unwrap();
        let first = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(handoff(&first)["requests"].as_array().unwrap().len(), 1);
        // The manager is already reading the old snapshot when a new request arrives.
        ask("另需定版时间轴").await;
        let done = json!({"action":"done"});
        act(db, &first, done.clone()).await;
        db.advance_plans().await.unwrap();
        let second = db.next_job(f.lead).await.unwrap().unwrap();
        assert_ne!(first.id, second.id);
        let requests = handoff(&second)["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["request"], "另需定版时间轴");
        act(db, &second, done).await;
        db.advance_plans().await.unwrap();
        assert!(db.next_job(f.lead).await.unwrap().is_none());
    }
    with_db(check).await;
}

#[tokio::test]
async fn optional_reminder_then_employee_request_reopens_the_same_handoff() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        approve_source(db, &f).await;
        delegate(db, &f, json!([])).await;
        db.advance_plans().await.unwrap();
        let reminder = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(reminder.purpose, "agenda");
        let prompt: Value = serde_json::from_str(&reminder.prompt).unwrap();
        assert_eq!(prompt["task_id"], json!(f.parent.into_uuid()));
        assert_eq!(handoff(&reminder)["unassigned"], json!(["animatic"]));
        let work = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(work.purpose, "execute");
        assert!(!work.prompt.contains("定版第42帧"));
        act(
            db,
            &reminder,
            json!({"action":"done","progress":"先由部门保留预演"}),
        )
        .await;
        for _ in 0..2 {
            db.advance_plans().await.unwrap();
            assert!(db.next_job(f.lead).await.unwrap().is_none());
        }
        // The employee continues working. Only a new request prompts a fresh manager turn.
        act(
            db,
            &work,
            json!({"action":"request_input","request":"请发预演核对动作","progress":"整理素材"}),
        )
        .await;
        let resumed = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(resumed.id, work.id);
        assert!(resumed.progress.contains("整理素材"));
        db.advance_plans().await.unwrap();
        let request = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(request.purpose, "agenda");
        assert_ne!(request.id, reminder.id);
        let asked = &handoff(&request)["requests"][0];
        assert_eq!(asked["request"], "请发预演核对动作");
        assert_eq!(asked["employee"], json!(f.staff.into_uuid()));
        act(
            db,
            &request,
            json!({"action":"forward_inputs","task_id":asked["task_id"],
            "inputs":[{"name":"animatic","required_at":"delivery"}],"progress":"补发预演"}),
        )
        .await;
        let response = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(response.id, request.id);
        act(db, &response, json!({"action":"done","progress":"已回复"})).await;
        db.advance_plans().await.unwrap();
        assert!(db.next_job(f.lead).await.unwrap().is_none());
        let resumed = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(resumed.purpose, "execute");
        assert!(resumed.prompt.contains("定版第42帧"));
    }
    with_db(check).await;
}
