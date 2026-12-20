use super::{
    employees::{profile, setup},
    with_db, Database,
};
use ai_company_application::{
    action,
    agenda::{AgendaStore, ControlPreparation, OpeningResearch, ResearchControl},
    memory::{Draft, MemoryService},
    organization::Assignment,
    project::{NewProject, ProjectStore},
    runtime::{Job, RuntimeStore, Step, Work},
};
use ai_company_domain::{
    memory::{Layer, Retire},
    AgentId, HumanId,
};
use serde_json::{json, Value};
use uuid::Uuid;

fn assignment(job: &Job) -> Value {
    serde_json::from_str(&job.prompt).unwrap()
}

fn action_step(job: &Job, action: Value) -> Step {
    let (outcome, progress) = action::decision(job, &action.to_string()).unwrap();
    Step {
        outcome,
        progress,
        input_tokens: 3,
        output_tokens: 2,
    }
}

#[tokio::test]
async fn opening_research_stays_private_and_is_preemptible() {
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let (artist, seat) = org
            .hire(
                profile("场景设计"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let me = seat.snapshot().id;
        let source = Uuid::new_v4();
        db.create_project(
            owner,
            NewProject {
                id: source,
                name: "首会".into(),
                lead: lead.into_uuid(),
                members: vec![],
            },
        )
        .await
        .unwrap();
        let request = || OpeningResearch {
            source,
            topic: "雨夜".into(),
            recipients: vec![me.into_uuid()],
            materials: vec![],
            web: false,
        };
        assert_eq!(db.prepare(owner, request()).await.unwrap().len(), 2);
        assert!(db.prepare(owner, request()).await.unwrap().is_empty());
        db.advance_plans().await.unwrap();
        let work = db.next_job(artist.id).await.unwrap().unwrap();
        let plan = serde_json::from_value(assignment(&work)["plan_id"].clone()).unwrap();
        assert_eq!(assignment(&work)["source"], "research");
        let available = action::available(&work);
        for name in [
            "request_hire",
            "message",
            "meet",
            "read_material",
            "request_support",
            "research",
        ] {
            assert!(!available.contains(&name));
        }
        let remember = |content| Draft {
            layer: Layer::Experience,
            key: "照明",
            content,
            sources: &[],
            expected: 0,
        };
        let memory = MemoryService::new(db, me);
        let old = memory.save(remember("本人的雨夜经验")).await.unwrap();
        MemoryService::new(db, lead)
            .save(remember("他人的雨夜经验"))
            .await
            .unwrap();
        db.checkpoint(
            &work,
            &action_step(
                &work,
                json!({"action":"recall","query":"雨夜","progress":"待比较"}),
            ),
        )
        .await
        .unwrap();
        let saved = db.next_job(artist.id).await.unwrap().unwrap();
        assert!(saved.prompt.contains("本人的雨夜经验"));
        assert!(!saved.prompt.contains("他人的雨夜经验"));
        let control = |action, step| ControlPreparation {
            source,
            id: plan,
            step,
            action,
        };
        db.control_preparation(owner, control(ResearchControl::Pause, saved.steps))
            .await
            .unwrap();
        let done = action_step(&saved, json!({"action":"done","progress":"过期结果"}));
        assert!(db.checkpoint(&saved, &done).await.is_err());
        assert!(db.next_job(artist.id).await.unwrap().is_none());
        assert!(db
            .control_preparation(owner, control(ResearchControl::Resume, saved.steps))
            .await
            .is_err());
        db.control_preparation(owner, control(ResearchControl::Resume, saved.steps + 1))
            .await
            .unwrap();
        let resumed = db.next_job(artist.id).await.unwrap().unwrap();
        assert_eq!(assignment(&resumed)["research"]["note"], "待比较");
        assert_eq!(assignment(&resumed)["research"]["delay_granted"], false);
        db.checkpoint(
            &resumed,
            &action_step(
                &resumed,
                json!({"action":"request_delay","reason":"需要核实","progress":"待比较"}),
            ),
        )
        .await
        .unwrap();
        db.control_preparation(owner, control(ResearchControl::Resume, resumed.steps + 1))
            .await
            .unwrap();
        let resumed = db.next_job(artist.id).await.unwrap().unwrap();
        assert_eq!(assignment(&resumed)["research"]["delay_granted"], true);
        memory.retire(old.id, Retire::Forget).await.unwrap();
        db.checkpoint(
            &resumed,
            &action_step(
                &resumed,
                json!({"action":"revisit","step":1,"progress":"已整理"}),
            ),
        )
        .await
        .unwrap();
        let active = db.next_job(artist.id).await.unwrap().unwrap();
        assert!(!active.prompt.contains("本人的雨夜经验"));
        assert_eq!(
            assignment(&active)["research"]["reading"]["matches"],
            json!([])
        );
        let meeting = |topic| Work::Opening {
            source,
            summarize: false,
            topic,
            discussion: "",
            prior_jobs: &[],
            materials: &[],
        };
        db.enqueue(me, meeting("首轮")).await.unwrap();
        assert!(db.prepare(owner, request()).await.is_err());
        let speech = db.next_job(artist.id).await.unwrap().unwrap();
        assert_eq!(speech.purpose, "meeting");
        assert_eq!(assignment(&speech)["private_preparation"]["note"], "已整理");
        assert_eq!(assignment(&speech)["private_preparation"]["ready"], false);
        db.checkpoint(
            &speech,
            &action_step(&speech, json!({"action":"done","progress":"公开观点"})),
        )
        .await
        .unwrap();
        let again = db.next_job(artist.id).await.unwrap().unwrap();
        assert_eq!(again.id, work.id);
        assert!(!action::available(&again).contains(&"request_delay"));
        db.checkpoint(
            &again,
            &action_step(&again, json!({"action":"done","progress":"会后笔记"})),
        )
        .await
        .unwrap();
        let visible = db.consultations(owner, source).await.unwrap();
        for secret in ["待比较", "已整理", "会后笔记", "本人的雨夜经验"] {
            assert!(!visible.to_string().contains(secret));
        }
        db.enqueue(me, meeting("后续会议")).await.unwrap();
        let later = db.next_job(artist.id).await.unwrap().unwrap();
        assert!(assignment(&later).get("private_preparation").is_none());
        db.close_consultations(owner, source).await.unwrap();
    }
    with_db(check).await;
}

#[tokio::test]
async fn continuing_research_does_not_disclose_a_meeting_to_absentees() {
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let chair = AgentId::from_uuid(
            sqlx::query_scalar("SELECT agent_id FROM employments WHERE id=$1")
                .bind(lead.into_uuid())
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let (absent, seat) = org
            .hire(
                profile("调研员"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let source = Uuid::new_v4();
        db.create_project(
            owner,
            NewProject {
                id: source,
                name: "独立调研".into(),
                lead: lead.into_uuid(),
                members: vec![],
            },
        )
        .await
        .unwrap();
        db.prepare(
            owner,
            OpeningResearch {
                source,
                topic: "街景".into(),
                recipients: vec![seat.snapshot().id.into_uuid()],
                materials: vec![],
                web: false,
            },
        )
        .await
        .unwrap();
        db.advance_plans().await.unwrap();
        let prep = db.next_job(absent.id).await.unwrap().unwrap();
        db.checkpoint(
            &prep,
            &action_step(
                &prep,
                json!({
                    "action":"request_delay","reason":"核对资料","progress":"我的笔记"
                }),
            ),
        )
        .await
        .unwrap();
        db.enqueue(
            lead,
            Work::Opening {
                source,
                summarize: true,
                topic: "街景",
                discussion: "",
                prior_jobs: &[],
                materials: &[],
            },
        )
        .await
        .unwrap();
        let summary = db.next_job(chair).await.unwrap().unwrap();
        assert_eq!(summary.purpose, "meeting");
        db.checkpoint(
            &summary,
            &action_step(
                &summary,
                json!({
                    "action":"done","progress":"仅限本轮参会者"
                }),
            ),
        )
        .await
        .unwrap();
        let resumed = db.next_job(absent.id).await.unwrap().unwrap();
        assert_eq!(assignment(&resumed)["research"]["note"], "我的笔记");
        assert!(assignment(&resumed)["research"]["meeting_summary"].is_null());
        assert!(!resumed.prompt.contains("仅限本轮参会者"));
        let own = db.next_job(chair).await.unwrap().unwrap();
        assert_eq!(
            assignment(&own)["research"]["meeting_summary"],
            "仅限本轮参会者"
        );
    }
    with_db(check).await;
}
