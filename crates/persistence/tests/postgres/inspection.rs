use super::{
    input_reminders::{approve_source, delegate, fixture, Fixture},
    with_db, Database,
};
use ai_company_application::{
    action,
    agenda::{AgendaStore, NewPlan},
    delivery::Outputs,
    organization::OrganizationService,
    runtime::{Job, Outcome, RuntimeStore, Step},
};
use ai_company_domain::{AgentId, EmploymentId};
use chrono::{Duration, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

async fn setup(db: &Database) -> (Fixture, Job, Uuid) {
    let f = fixture(db).await;
    approve_source(db, &f).await;
    delegate(db, &f, json!([{"name":"animatic","required_at":"execute"}])).await;
    let work = db.next_job(f.worker).await.unwrap().unwrap();
    assert_eq!(work.purpose, "execute");
    assert_eq!(inspection(&work)["can_share"], true);
    let task = sqlx::query_scalar("SELECT task_id FROM runtime_jobs WHERE id=$1")
        .bind(work.id)
        .fetch_one(db.pool())
        .await
        .unwrap();
    (f, work, task)
}

fn inspection(job: &Job) -> &Value {
    &job.coordination.as_ref().unwrap()["inspection"]
}

fn step(outcome: Outcome, progress: impl ToString) -> Step {
    Step {
        outcome,
        progress: progress.to_string(),
        input_tokens: 0,
        output_tokens: 0,
    }
}

async fn act(db: &Database, job: &Job, command: Value) {
    let (outcome, progress) = action::decision(job, &command.to_string()).unwrap();
    assert_eq!(
        outcome,
        if command["action"] == "done" {
            Outcome::Done
        } else {
            Outcome::Coordinate
        }
    );
    db.checkpoint(job, &step(outcome, progress)).await.unwrap();
}

pub(super) async fn personal_agenda(db: &Database, employee: EmploymentId) -> (AgentId, Job) {
    db.create_plan(
        employee,
        NewPlan {
            request_id: Uuid::new_v4(),
            title: "查看当前成果".into(),
            task_id: None,
            due_at: Some(Utc::now() - Duration::minutes(1)),
            wake_on: None,
            automatic: true,
        },
    )
    .await
    .unwrap();
    db.advance_plans().await.unwrap();
    let who = AgentId::from_uuid(
        sqlx::query_scalar("SELECT agent_id FROM employments WHERE id=$1")
            .bind(employee.into_uuid())
            .fetch_one(db.pool())
            .await
            .unwrap(),
    );
    let agenda = db.next_job(who).await.unwrap().unwrap();
    assert_eq!(agenda.purpose, "agenda");
    (who, agenda)
}

async fn task_record(db: &Database, task: Uuid) -> (String, i32, i64, i64) {
    sqlx::query_as(
        "SELECT state,version,(SELECT count(*) FROM task_events WHERE task_id=$1),
        (SELECT count(*) FROM task_submissions WHERE task_id=$1) FROM tasks WHERE id=$1",
    )
    .bind(task)
    .fetch_one(db.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn association_claims_each_event_once_and_rechecks_the_source() {
    use ai_company_application::knowledge::KnowledgeStore;

    async fn check(db: &Database) {
        let (f, work, _) = setup(db).await;
        let model = std::sync::Arc::new(super::semantic::Model::default());
        let indexed = db.clone().with_embeddings(Some(model.clone()));
        let save = |v| serde_json::from_value(v).unwrap();
        let source = indexed
            .knowledge(
                f.staff,
                &save(json!({"op":"save_knowledge",
            "title":"混音经验","content":"背景声太大时盖住了脚步声"})),
            )
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            indexed.association_candidates(&work),
            indexed.association_candidates(&work)
        );
        let claims: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].0, "制作初混\n核对动作帧");
        assert_eq!(claims[0].1[0]["id"], source["id"]);
        indexed
            .knowledge(
                f.staff,
                &save(json!({"op":"revise_knowledge","id":source["id"],
            "expected":1,"title":"混音经验","content":"按动作帧核对脚步声"})),
            )
            .await
            .unwrap();
        let old = json!({"source":"knowledge","id":source["id"],"version":1,
            "title":"混音经验","type":"reference","reason":"旧版本"});
        assert!(indexed
            .finish_association(&work, 10, 2, vec![old])
            .await
            .unwrap()
            .unwrap()
            .is_empty());
        let usage = || {
            sqlx::query_as::<_, (i32, i64)>(
                "SELECT e.version,u.usage_count FROM knowledge_usage u
                 JOIN memory_entries e ON e.agent_id=u.agent_id AND e.id=u.revision
                 WHERE u.agent_id=$1 AND e.entry_key=$2",
            )
            .bind(f.worker.into_uuid())
            .bind(source["id"].as_str().unwrap())
            .fetch_all(db.pool())
        };
        assert!(usage().await.unwrap().is_empty());
        act(
            db,
            &work,
            json!({"action":"request_inspection","outputs":{"mix":"原声"},
            "question":"动作清楚吗","progress":"新的想法"}),
        )
        .await;
        db.advance_plans().await.unwrap();
        let next = db.next_job(f.worker).await.unwrap().unwrap();
        assert!(indexed
            .association_candidates(&next)
            .await
            .unwrap()
            .is_none());
        act(
            db,
            &next,
            json!({"action":"open_knowledge","question":"查阅混音"}),
        )
        .await;
        let manager = db.next_job(f.lead).await.unwrap().unwrap();
        act(
            db,
            &manager,
            json!({"action":"inspection_feedback",
            "snapshot":inspection(&manager)["current"]["snapshot"],
            "feedback":"脚步声不够突出","progress":"已反馈"}),
        )
        .await;
        let reading = db.next_job(f.worker).await.unwrap().unwrap();
        assert!(indexed
            .association_candidates(&reading)
            .await
            .unwrap()
            .is_none());
        act(db, &reading, json!({"action":"finish_knowledge"})).await;
        let resumed = db.next_job(f.worker).await.unwrap().unwrap();
        let (context, items) = indexed
            .association_candidates(&resumed)
            .await
            .unwrap()
            .unwrap();
        assert!(context.contains("脚步声不够突出") && !context.contains("新的想法"));
        assert_eq!(
            items.len(),
            1,
            "the triggering feedback cannot recommend itself"
        );
        assert_eq!(items[0]["version"], 2);
        let restarted = db.clone().with_embeddings(Some(model));
        assert!(restarted
            .association_candidates(&resumed)
            .await
            .unwrap()
            .is_none());
        let hint = json!({"source":"knowledge","id":source["id"],"version":2,
            "title":"混音经验","type":"reference","reason":"核对脚步声"});
        let visible = indexed
            .finish_association(&resumed, 0, 0, vec![hint.clone()])
            .await
            .unwrap()
            .unwrap();
        assert_eq!(visible, vec![hint]);
        assert_eq!(usage().await.unwrap(), [(2, 1)]);
        for offset in [0, 12] {
            indexed
                .knowledge(
                    f.staff,
                    &save(json!({"op":"read_knowledge","id":source["id"],"offset":offset})),
                )
                .await
                .unwrap();
        }
        assert_eq!(usage().await.unwrap(), [(2, 2)]);
        db.pause(f.staff, resumed.id).await.unwrap();
        assert!(indexed
            .finish_association(&resumed, 3, 1, vec![])
            .await
            .unwrap()
            .is_none());
        let status = db.status(f.staff, resumed.id).await.unwrap().unwrap();
        assert_eq!((status.input_tokens, status.output_tokens), (13, 3));
    }
    with_db(check).await;
}

#[tokio::test]
async fn knowledge_action_can_cite_the_inspected_preview_before_delivery() {
    use ai_company_application::knowledge::KnowledgeStore;
    async fn check(db: &Database) {
        let (f, work, task) = setup(db).await;
        let before = task_record(db, task).await;
        act(
            db,
            &work,
            json!({"action":"request_inspection","outputs":{"mix":"第一版原声"},
            "question":"动作清楚吗","progress":"继续制作"}),
        )
        .await;
        db.advance_plans().await.unwrap();
        let manager = db.next_job(f.lead).await.unwrap().unwrap();
        let snapshot = inspection(&manager)["current"]["snapshot"].clone();
        act(
            db,
            &manager,
            json!({"action":"inspection_feedback","snapshot":snapshot,
            "feedback":"脚步声不够突出","progress":"已反馈"}),
        )
        .await;
        let worker = db.next_job(f.worker).await.unwrap().unwrap();
        act(
            db,
            &worker,
            json!({"action":"show_progress","outputs":{"mix":"第二版原声"},"progress":"继续调整"}),
        )
        .await;
        let worker = db.next_job(f.worker).await.unwrap().unwrap();
        act(
            db,
            &worker,
            json!({"action":"open_knowledge","question":"回查混音检查意见"}),
        )
        .await;
        let lookup = async |request: Value| {
            let job = db.next_job(f.worker).await.unwrap().unwrap();
            act(db, &job, json!({"action":"knowledge","request":request})).await;
            let next = db.next_job(f.worker).await.unwrap().unwrap();
            assert!(!next.progress.contains("脚步声"));
            next.coordination.unwrap()["knowledge"].clone()
        };
        let result = lookup(json!({"op":"work_history","query":"脚步声"})).await;
        db.pause(worker.employment, worker.id).await.unwrap();
        db.resume_execution(worker.employment, worker.id)
            .await
            .unwrap();
        let resumed = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(resumed.coordination.unwrap()["knowledge"], result);
        let hit = &result["items"][0];
        assert_eq!(hit["kind"], "inspection");
        assert_eq!(hit["preview_version"], 1);
        assert!(hit["submission_version"].is_null());
        let record = &hit["record"];
        let cmd = json!({"op":"read_evidence","record":record,"part":"snapshot"});
        assert!(db
            .knowledge(f.publisher, &serde_json::from_value(cmd.clone()).unwrap())
            .await
            .is_err());
        let page = lookup(cmd).await;
        assert!(page["text"].as_str().unwrap().contains("第一版原声"));
        let note = lookup(
            json!({"op":"save_knowledge","title":"混音","content":"核对脚步声",
            "evidence":[record]}),
        )
        .await;
        let saved = lookup(json!({"op":"read_knowledge","id":note["id"]})).await;
        assert_eq!(saved["evidence"][0]["record"], *record);
        let reading = db.next_job(f.worker).await.unwrap().unwrap();
        act(db, &reading, json!({"action":"finish_knowledge"})).await;
        let restored = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(restored.progress, worker.progress);
        assert_eq!(inspection(&restored), inspection(&worker));
        assert_eq!(task_record(db, task).await, before);
    }
    with_db(check).await;
}

#[tokio::test]
async fn employee_request_never_pauses_the_job_and_feedback_stays_on_the_requested_version() {
    async fn check(db: &Database) {
        let (f, work, task) = setup(db).await;
        let before = task_record(db, task).await;
        assert_eq!(before.0, "working");
        assert_eq!(before.3, 0);
        let request = json!({"action":"request_inspection","outputs":{"mix":"第一版原声"},
            "question":"能否听出动作变化？","progress":"只供本人查看的制作笔记"});
        let mut mixed = request.clone();
        mixed["approve"] = json!(true);
        assert!(action::decision(&work, &mixed.to_string()).is_none());
        act(db, &work, request).await;

        // The next checkpoint can precede even the manager's first wake-up.
        let next = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(next.id, work.id);
        assert_eq!(next.steps, work.steps + 1);
        act(
            db,
            &next,
            json!({"action":"show_progress","outputs":{"mix":"第二版原声"},"progress":"继续调整"}),
        )
        .await;
        let continuing = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(continuing.id, work.id);
        db.advance_plans().await.unwrap();
        let manager = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(manager.purpose, "agenda");
        assert_eq!(inspection(&manager)["reminder"], true);
        let first = &inspection(&manager)["current"];
        assert_eq!(first["task_id"], json!(task));
        assert_eq!(first["employee"], json!(f.staff.into_uuid()));
        assert_eq!(first["version"], 1);
        assert_eq!(first["question"], "能否听出动作变化？");
        assert_eq!(first["outputs"]["mix"], "第一版原声");
        assert!(!manager.prompt.contains("只供本人查看"));
        assert!(!manager
            .coordination
            .as_ref()
            .unwrap()
            .to_string()
            .contains("只供本人查看"));
        assert!(!action::available(&manager).contains(&"approve"));
        let message = "第一版的动作变化不够突出";
        act(
            db,
            &manager,
            json!({"action":"inspection_feedback","snapshot":first["snapshot"],
            "feedback":message,"progress":"已反馈"}),
        )
        .await;
        let agenda = db.next_job(f.lead).await.unwrap().unwrap();
        act(db, &agenda, json!({"action":"done"})).await;
        db.advance_plans().await.unwrap();
        assert!(db.next_job(f.lead).await.unwrap().is_none());

        // A message cannot invalidate an in-flight, otherwise authorized turn.
        db.checkpoint(&continuing, &step(Outcome::Continue, "调整音量"))
            .await
            .unwrap();
        let resumed = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(resumed.id, work.id);
        let feedback = &inspection(&resumed)["feedback"][0];
        assert_eq!(feedback["snapshot"], first["snapshot"]);
        assert_eq!(feedback["version"], 1);
        assert_eq!(feedback["feedback"], message);
        assert_eq!(task_record(db, task).await, before);

        db.checkpoint(
            &resumed,
            &step(
                Outcome::Done,
                json!({"progress":"完成","outputs":{"mix":"正式混音"}}),
            ),
        )
        .await
        .unwrap();
        db.advance_deliveries().await.unwrap();
        db.advance_deliveries().await.unwrap();
        let review = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        assert!(review.prompt.contains("正式混音"));
        assert!(!review.prompt.contains("第一版原声"));
        assert_eq!(task_record(db, task).await.3, 1);
    }
    with_db(check).await;
}

#[tokio::test]
async fn pending_inspection_does_not_gate_submission_or_replace_formal_review() {
    async fn check(db: &Database) {
        let (f, work, task) = setup(db).await;
        act(db,&work,json!({"action":"request_inspection","outputs":{"mix":"早期小样"},"progress":"继续修改"})).await;
        db.advance_plans().await.unwrap();
        // No manager decision has been made when the worker submits.
        let worker = db.next_job(f.worker).await.unwrap().unwrap();
        db.checkpoint(
            &worker,
            &step(
                Outcome::Done,
                json!({"progress":"成片已核对","outputs":{"mix":"最终交付"}}),
            ),
        )
        .await
        .unwrap();
        db.advance_deliveries().await.unwrap();
        db.advance_deliveries().await.unwrap();
        let submitted = task_record(db, task).await;
        assert_eq!(submitted.0, "submitted");
        assert_eq!(submitted.3, 1);
        let reminder = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(reminder.purpose, "agenda");
        assert_eq!(
            inspection(&reminder)["current"]["outputs"]["mix"],
            "早期小样"
        );
        act(db, &reminder, json!({"action":"done"})).await;
        assert_eq!(task_record(db, task).await, submitted);
        let review = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        assert!(review.prompt.contains("最终交付"));
        assert!(!review.prompt.contains("早期小样"));
        db.checkpoint(&review, &step(Outcome::Done, json!({"action":"approve"})))
            .await
            .unwrap();
        db.advance_deliveries().await.unwrap();
        assert_eq!(task_record(db, task).await.0, "completed");
    }
    with_db(check).await;
}

#[tokio::test]
async fn manager_can_open_an_unsolicited_snapshot_but_cannot_exceed_current_authority() {
    async fn check(db: &Database) {
        let (f, work, task) = setup(db).await;
        // A checkpoint of a named output is sufficient. Identical later
        // checkpoints must not manufacture additional versions or reminders.
        let outputs: Outputs = [("mix".to_owned(), json!("原声样片"))].into();
        let mut running = work;
        for progress in ["完成拟音", "正在核对"] {
            db.checkpoint_with_preview(
                &running,
                &step(Outcome::Continue, progress),
                None,
                Some(&outputs),
            )
            .await
            .unwrap();
            running = db.next_job(f.worker).await.unwrap().unwrap();
        }
        db.advance_plans().await.unwrap();
        assert!(db.next_job(f.lead).await.unwrap().is_none());
        let (_, agenda) = personal_agenda(db, f.plan.employment).await;
        let inspect = json!({"action":"inspect_work","task_id":task,"progress":"查看样片"});
        act(db, &agenda, inspect.clone()).await;
        let manager = db.next_job(f.lead).await.unwrap().unwrap();
        let first = &inspection(&manager)["current"];
        assert_eq!(first["outputs"]["mix"], "原声样片");
        assert_eq!(first["version"], 1);
        act(db,&running,json!({"action":"show_progress","outputs":{"mix":"已加入环境声"},"progress":"阶段调整"})).await;
        let pinned = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(
            inspection(&pinned)["current"]["snapshot"],
            first["snapshot"]
        );
        act(db, &pinned, inspect.clone()).await;
        let latest = db.next_job(f.lead).await.unwrap().unwrap();
        let second = &inspection(&latest)["current"];
        assert_eq!(second["outputs"]["mix"], "已加入环境声");
        assert_eq!(second["version"], 2);
        let old_feedback = json!({"action":"inspection_feedback","snapshot":first["snapshot"],
            "feedback":"只针对第一版","progress":"写反馈"});
        assert!(action::decision(&latest, &old_feedback.to_string()).is_none());
        let mut revisit = inspect.clone();
        revisit["snapshot"] = first["snapshot"].clone();
        act(db, &latest, revisit.clone()).await;
        let earlier = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(
            inspection(&earlier)["current"]["outputs"]["mix"],
            "原声样片"
        );

        // An unrelated colleague cannot gain access by guessing both IDs.
        let (outsider, stranger) = personal_agenda(db, f.publisher).await;
        assert!(action::decision(&stranger, &revisit.to_string()).is_none());
        db.checkpoint(&stranger, &step(Outcome::Coordinate, revisit))
            .await
            .unwrap();
        let stranger = db.next_job(outsider).await.unwrap().unwrap();
        assert!(inspection(&stranger)["current"].is_null());
        assert!(!stranger
            .coordination
            .as_ref()
            .unwrap()
            .to_string()
            .contains("原声样片"));

        OrganizationService::new(db, f.owner)
            .suspend(f.staff, 1)
            .await
            .unwrap();
        let refreshed = db.next_job(f.lead).await.unwrap().unwrap();
        assert!(inspection(&refreshed)["current"].is_null());
        assert!(!refreshed
            .coordination
            .as_ref()
            .unwrap()
            .to_string()
            .contains("原声样片"));
        db.checkpoint(&earlier, &step(Outcome::Coordinate, old_feedback))
            .await
            .unwrap();
        let sent: i64 =
            sqlx::query_scalar("SELECT count(*) FROM work_inspections WHERE feedback IS NOT NULL")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(sent, 0);
    }
    with_db(check).await;
}

#[tokio::test]
async fn manager_request_before_the_first_snapshot_allows_work_and_a_later_check() {
    async fn check(db: &Database) {
        let (f, work, task) = setup(db).await;
        let (_, agenda) = personal_agenda(db, f.plan.employment).await;
        act(
            db,
            &agenda,
            json!({"action":"inspect_work","task_id":task,"progress":"想先看初混"}),
        )
        .await;
        let manager = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(manager.id, agenda.id);
        assert!(inspection(&manager)["current"].is_null());
        act(
            db,
            &manager,
            json!({"action":"done","progress":"等员工方便时再看"}),
        )
        .await;
        let live = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(live.id, work.id);
        assert_eq!(inspection(&live)["requested"], true);
        db.checkpoint(&live, &step(Outcome::Continue, "正在制作，不公开内部过程"))
            .await
            .unwrap();
        db.advance_plans().await.unwrap();
        assert!(db.next_job(f.lead).await.unwrap().is_none());
        let live = db.next_job(f.worker).await.unwrap().unwrap();
        act(db,&live,json!({"action":"show_progress","outputs":{"mix":"已备好的阶段片段"},"progress":"继续工作"})).await;
        db.advance_plans().await.unwrap();
        let check = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(check.purpose, "agenda");
        assert_ne!(check.id, agenda.id);
        assert_eq!(
            inspection(&check)["current"]["outputs"]["mix"],
            "已备好的阶段片段"
        );
        assert!(!check
            .coordination
            .as_ref()
            .unwrap()
            .to_string()
            .contains("不公开内部过程"));
        act(db, &check, json!({"action":"done"})).await;
        db.advance_plans().await.unwrap();
        assert!(db.next_job(f.lead).await.unwrap().is_none());
        assert_eq!(db.next_job(f.worker).await.unwrap().unwrap().id, work.id);
        assert_eq!(task_record(db, task).await.3, 0);
    }
    with_db(check).await;
}
