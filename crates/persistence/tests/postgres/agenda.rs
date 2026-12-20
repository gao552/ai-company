use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::{
    agenda::{AgendaStore, NewPlan, PlanAction, Trigger},
    meeting::{Booking, MeetingStore, Response},
    message::MessageService,
    organization::Assignment,
    runtime::{Outcome, RuntimeStore, Step},
};
use ai_company_persistence::Database;
use chrono::{Duration, Utc};
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
async fn agenda_is_opt_in_private_and_fires_once() {
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let (person, worker) = org
            .hire(
                profile("成员"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let emp = worker.snapshot().id;
        let plan = |wake_on| NewPlan {
            request_id: Uuid::new_v4(),
            title: "个人记录".into(),
            task_id: None,
            automatic: true,
            due_at: Some(Utc::now() + Duration::minutes(1)),
            wake_on,
        };
        assert!(db
            .create_plan(emp, plan(Some(Trigger::Progress)))
            .await
            .is_err());
        let mail = MessageService::new(db, lead);
        mail.send(emp, Uuid::new_v4(), "过去的消息").await.unwrap();
        let id = db
            .create_plan(emp, plan(Some(Trigger::Message)))
            .await
            .unwrap();
        let start = Utc::now() + Duration::hours(1);
        let booking = db
            .book(
                lead,
                Booking {
                    kind: "ad_hoc".into(),
                    topic: "通知".into(),
                    starts_at: start,
                    ends_at: start + Duration::minutes(5),
                    invitees: vec![emp.into_uuid()],
                },
            )
            .await
            .unwrap();
        db.respond(lead, booking, Response::Cancel).await.unwrap();
        db.advance_plans().await.unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
        mail.send(emp, Uuid::new_v4(), "需要沟通").await.unwrap();
        let (a, b) = tokio::join!(db.advance_plans(), db.advance_plans());
        a.unwrap();
        b.unwrap();
        let work = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(work.purpose, "agenda");
        assert!(work.prompt.contains("需要沟通") && !work.prompt.contains("过去的消息"));
        let action = |value: serde_json::Value| Step {
            outcome: Outcome::Coordinate,
            progress: value.to_string(),
            input_tokens: 1,
            output_tokens: 1,
        };
        let reply = action(
            json!({"action":"message","recipient":lead.into_uuid(),"body":"收到","progress":"工作笔记"}),
        );
        db.checkpoint(&work, &reply).await.unwrap();
        assert!(db.checkpoint(&work, &reply).await.is_err());
        let received = MessageService::new(db, lead).pending(10).await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].body, "收到");
        let work = db.next_job(person.id).await.unwrap().unwrap();
        let meeting = action(
            json!({"action":"meet","topic":"讨论","invitees":[lead.into_uuid()],"progress":"工作笔记"}),
        );
        db.checkpoint(&work, &meeting).await.unwrap();
        db.advance_deliveries().await.unwrap();
        assert_eq!(db.ready_agents().await.unwrap().len(), 1);
        db.act_on_plan(emp, id, PlanAction::Cancel, None)
            .await
            .unwrap();
        db.advance_deliveries().await.unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
        assert_eq!(db.agenda(emp).await.unwrap()[0]["state"], "cancelled");
        let mut immediate = plan(None);
        immediate.due_at = Some(Utc::now() - Duration::seconds(1));
        let id = db.create_plan(emp, immediate).await.unwrap();
        db.advance_plans().await.unwrap();
        let pending = db.create_plan(emp, plan(None)).await.unwrap();
        let job = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(
            job.coordination.as_ref().unwrap()["pending_plans"][0]["id"],
            json!(pending)
        );
        db.checkpoint(
            &job,
            &action(json!({"action":"cancel_plan","plan_id":pending,"progress":"计划调整"})),
        )
        .await
        .unwrap();
        let job = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(
            job.coordination.as_ref().unwrap()["pending_plans"],
            json!([])
        );
        assert!(!job.prompt.contains("需要沟通"));
        let failed = Step {
            outcome: Outcome::Failed,
            progress: "failed".into(),
            input_tokens: 0,
            output_tokens: 0,
        };
        db.checkpoint(&job, &failed).await.unwrap();
        db.act_on_plan(emp, id, PlanAction::Retry, None)
            .await
            .unwrap();
        let resumed = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(job.id, resumed.id);
        db.act_on_plan(emp, id, PlanAction::Complete, Some("本人已处理".into()))
            .await
            .unwrap();
        assert!(db.checkpoint(&resumed, &failed).await.is_err());
        assert!(db.ready_agents().await.unwrap().is_empty());
    }
    with_db(check).await;
}

#[tokio::test]
async fn work_calendar_and_reassignment_preserve_personal_choice() {
    use ai_company_application::work_profile::ProfileStore;
    use ai_company_domain::HumanId;
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let role = org.create_position("分析", vec![]).await.unwrap();
        let assignment = Assignment {
            manager_id: Some(lead),
            ..root
        };
        let (person, emp) = org
            .hire(
                profile("同事"),
                Assignment {
                    position_id: role.id,
                    ..assignment
                },
            )
            .await
            .unwrap();
        let actor = emp.snapshot().id;
        let request = Uuid::new_v4();
        sqlx::query("INSERT INTO hiring_requests(id,requester_employment_id,role_title,skills_required,reason,status)
                     VALUES($1,$2,'分析','质量检查','业务需要','fulfilled')")
            .bind(request).bind(lead.into_uuid()).execute(db.pool()).await.unwrap();
        sqlx::query("INSERT INTO role_training(request_id,position_id,employment_id,completed_at,handbook,progress)
                     VALUES($1,$2,$3,now(),$4,$5)")
            .bind(request).bind(role.id.into_uuid()).bind(actor.into_uuid())
            .bind(json!({"concepts":"仅本岗位","standards":[{"name":"范围"},{},{}]}))
            .bind(json!({"notes":"私有学习记录"})).execute(db.pool()).await.unwrap();
        assert_eq!(
            db.work_profile(actor).await.unwrap()["training"]["concepts"],
            "仅本岗位"
        );
        assert!(db.work_profile(lead).await.unwrap()["training"].is_null());
        let mut input = json!({
            "position_id":role.id.into_uuid(),
            "duty":{"version":0,"description":"整理本周资料","local_time":"00:00","automatic":false,"cadence":"weekly"},
            "initiative":{"version":0,"description":"喜欢独立探索","local_time":"00:00","automatic":false,"cadence":"workdays"}
        });
        db.update_work_profile(owner, actor, serde_json::from_value(input.clone()).unwrap())
            .await
            .unwrap();
        // Make today the only weekday in scope, then declare it a holiday.
        sqlx::query("UPDATE work_policy SET weekdays=ARRAY[extract(isodow FROM now() AT TIME ZONE 'Asia/Shanghai')::smallint],
            holidays=ARRAY[(now() AT TIME ZONE 'Asia/Shanghai')::date]").execute(db.pool()).await.unwrap();
        db.advance_plans().await.unwrap();
        assert_eq!(db.agenda(actor).await.unwrap(), json!([]));
        sqlx::query("UPDATE work_policy SET holidays='{}'")
            .execute(db.pool())
            .await
            .unwrap();
        db.advance_plans().await.unwrap();
        assert_eq!(db.agenda(actor).await.unwrap()[0]["state"], "due");
        assert!(db.next_job(person.id).await.unwrap().is_none());
        // Switch that reminder to automatic handling. No duplicate live plans.
        input["duty"]["version"] = json!(1);
        input["initiative"]["version"] = json!(1);
        input["duty"]["automatic"] = json!(true);
        db.update_work_profile(owner, actor, serde_json::from_value(input).unwrap())
            .await
            .unwrap();
        db.advance_plans().await.unwrap();
        let old = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(old.purpose, "agenda");
        assert!(old.prompt.contains("仅本岗位") && !old.prompt.contains("私有学习记录"));
        org.reassign(actor, 1, assignment).await.unwrap();
        assert!(db.next_job(person.id).await.unwrap().is_none());
        assert!(db
            .checkpoint(
                &old,
                &Step {
                    outcome: Outcome::Done,
                    progress: "late".into(),
                    input_tokens: 0,
                    output_tokens: 0
                }
            )
            .await
            .is_err());
        db.advance_plans().await.unwrap();
        let mine = db.work_profile(actor).await.unwrap();
        assert!(mine["training"].is_null());
        assert_eq!(mine["duty"]["cadence"], "off");
        assert_eq!(mine["initiative"]["description"], "喜欢独立探索");
        let plans = db.agenda(actor).await.unwrap();
        assert_eq!(plans[0]["source"], "initiative");
        assert_eq!(plans[0]["state"], "due");
        assert_eq!(plans[1]["state"], "obsolete");
        assert!(db.ready_agents().await.unwrap().is_empty());
        let id = serde_json::from_value(plans[0]["id"].clone()).unwrap();
        db.act_on_plan(actor, id, PlanAction::Idle, None)
            .await
            .unwrap();
        db.advance_plans().await.unwrap();
        assert_eq!(db.agenda(actor).await.unwrap()[0]["state"], "idle");
    }
    with_db(check).await;
}

#[tokio::test]
async fn hiring_does_not_publish_the_request_or_finish_the_job() {
    async fn check(db: &Database) {
        use ai_company_application::{
            action::{available, decision},
            runtime::Work,
        };
        let (org, root, lead) = setup(db).await;
        let (person, worker) = org
            .hire(
                profile("成员"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let agent = db.ready_agents().await.unwrap();
        assert!(agent.is_empty());
        let source = Uuid::new_v4();
        let opening = Work::Opening {
            source,
            prior_jobs: &[],
            materials: &[],
            topic: "征询",
            summarize: false,
            discussion: "",
        };
        let id = db.enqueue(lead, opening).await.unwrap();
        let boss = db.ready_agents().await.unwrap()[0];
        let job = db.next_job(boss).await.unwrap().unwrap();
        let request = |title: &str| {
            json!({"action":"request_hire","role":{"role_title":title,
            "responsibilities":"核对交接","skills_required":"准确记录","reason":"缺人"}})
            .to_string()
        };
        assert!(available(&job).contains(&"request_hire"));
        assert!(decision(&job, &request(" ")).is_none());
        let step = |title: &str| Step {
            outcome: Outcome::Coordinate,
            progress: request(title),
            input_tokens: 1,
            output_tokens: 1,
        };
        db.checkpoint(&job, &step("记录员")).await.unwrap();
        assert!(db.checkpoint(&job, &step("另一个岗位")).await.is_err());
        let next = db.next_job(boss).await.unwrap().unwrap();
        assert_eq!(next.id, id);
        assert!(next.progress.is_empty());
        assert!(next.prompt.contains("记录员"));
        db.checkpoint(&next, &step("记录员")).await.unwrap();
        let next = db.next_job(boss).await.unwrap().unwrap();
        db.checkpoint(
            &next,
            &Step {
                outcome: Outcome::Done,
                progress: "公开意见".into(),
                input_tokens: 1,
                output_tokens: 1,
            },
        )
        .await
        .unwrap();
        db.enqueue(worker.snapshot().id, opening).await.unwrap();
        let other = db.next_job(person.id).await.unwrap().unwrap();
        assert!(decision(&other, &request("越权")).is_none());
        assert!(db.checkpoint(&other, &step("越权")).await.is_err());
        db.create_plan(
            lead,
            NewPlan {
                request_id: Uuid::new_v4(),
                title: "例行安排".into(),
                task_id: None,
                automatic: true,
                due_at: Some(Utc::now() - Duration::seconds(1)),
                wake_on: None,
            },
        )
        .await
        .unwrap();
        db.advance_plans().await.unwrap();
        let daily = db.next_job(boss).await.unwrap().unwrap();
        assert!(decision(&daily, &request("复核员")).is_some());
        db.checkpoint(&daily, &step("复核员")).await.unwrap();
        let rows: Vec<(String, String, Uuid)> = sqlx::query_as(
            "SELECT origin,role_title,requesting_department_id FROM hiring_requests
            WHERE status='pending' AND related_task_id IS NULL ORDER BY origin",
        )
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "concept".into(),
                    "记录员".into(),
                    root.department_id.into_uuid()
                ),
                (
                    "daily".into(),
                    "复核员".into(),
                    root.department_id.into_uuid()
                )
            ]
        );
        assert_eq!(db.next_job(boss).await.unwrap().unwrap().id, daily.id);
    }
    with_db(check).await;
}
