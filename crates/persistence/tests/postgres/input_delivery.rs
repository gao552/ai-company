use super::{
    input_reminders::{approve_source, delegate, fixture},
    with_db, Database,
};
use ai_company_application::{
    delivery::DeliveryStore,
    runtime::{Job, Outcome, RuntimeStore, Step},
};
use ai_company_domain::identity::TaskId;
use serde_json::{json, Value};

fn submission(label: &str) -> Step {
    Step {
        outcome: Outcome::Done,
        progress: json!({"progress":"完成","outputs":{"mix":label}}).to_string(),
        input_tokens: 0,
        output_tokens: 0,
    }
}

fn select(when: &str) -> Value {
    json!([{"name":"animatic","required_at":when}])
}

async fn task(db: &Database, job: &Job) -> TaskId {
    TaskId::from_uuid(
        sqlx::query_scalar("SELECT task_id FROM runtime_jobs WHERE id=$1")
            .bind(job.id)
            .fetch_one(db.pool())
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn input_delivery_unknown_names_do_not_create_partial_work_or_grant_access() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        let mut invalid = select("execute");
        invalid
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"other_department","required_at":"reference"}));
        // Bypass the model reply validator. Persistence must independently
        // reject a guessed name, including any valid item in the same batch.
        delegate(db, &f, invalid).await;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks WHERE parent_id=$1")
            .bind(f.parent.into_uuid())
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 0);
        assert!(db.next_job(f.worker).await.unwrap().is_none());
        let plan = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(plan.id, f.plan.id);
        assert!(plan.progress.contains("未创建子任务"));
    }
    with_db(check).await;
}

#[tokio::test]
async fn input_delivery_late_start_dependency_holds_only_the_assigned_work() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        delegate(db, &f, json!([])).await;
        db.advance_plans().await.unwrap();
        let reminder = db.next_job(f.lead).await.unwrap().unwrap();
        let work = db.next_job(f.worker).await.unwrap().unwrap();
        let child = task(db, &work).await;
        let send = |to: TaskId| Step {
            outcome: Outcome::Coordinate,
            progress: json!({"action":"forward_inputs","task_id":to.into_uuid(),
                "inputs":select("execute"),"progress":"安排资料"})
            .to_string(),
            input_tokens: 0,
            output_tokens: 0,
        };
        db.checkpoint(&reminder, &send(f.upstream)).await.unwrap();
        let reminder = db.next_job(f.lead).await.unwrap().unwrap();
        assert!(reminder.progress.contains("未转交"));
        assert!(db.next_job(f.worker).await.unwrap().is_some());
        db.checkpoint(&reminder, &send(child)).await.unwrap();
        assert!(db.next_job(f.worker).await.unwrap().is_none());
        let manager = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(
            manager.coordination.as_ref().unwrap()["handoff"]["unassigned"],
            json!([])
        );
        db.checkpoint(&manager, &send(child)).await.unwrap();
        let transfers: i64 = sqlx::query_scalar("SELECT count(*) FROM task_input_transfers")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(transfers, 1);
        approve_source(db, &f).await;
        let next = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(next.id, work.id);
        assert!(next.prompt.contains("定版第42帧"));
    }
    with_db(check).await;
}

#[tokio::test]
async fn input_delivery_waits_at_start_only_if_chosen() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        delegate(db, &f, select("execute")).await;
        db.advance_plans().await.unwrap();
        assert!(db.next_job(f.worker).await.unwrap().is_none());
        assert!(db.next_job(f.lead).await.unwrap().is_none());
        approve_source(db, &f).await;
        db.advance_deliveries().await.unwrap();
        let job = db.next_job(f.worker).await.unwrap().unwrap();
        let assignment: Value = serde_json::from_str(&job.prompt).unwrap();
        assert_eq!(assignment["resolved_inputs"]["animatic"], "定版第42帧");
        let input = ai_company_application::context::ContextBuilder::model_input(&job).unwrap();
        assert_eq!(input.user.matches("定版第42帧").count(), 1);
        assert_eq!(
            db.task_inputs(f.staff, task(db, &job).await, "execute")
                .await
                .unwrap()["animatic"],
            "定版第42帧"
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn input_delivery_requires_a_fresh_decision_when_the_preparation_is_done() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        delegate(db, &f, select("delivery")).await;
        let job = db.next_job(f.worker).await.unwrap().unwrap();
        assert!(!job.prompt.contains("定版第42帧"));
        assert_eq!(
            job.coordination.as_ref().unwrap()["handoff"]["inputs"][0]["ready"],
            false
        );
        db.checkpoint(&job, &submission("占位稿")).await.unwrap();
        assert_eq!(
            db.status(f.staff, job.id).await.unwrap().unwrap().state,
            "waiting"
        );
        db.advance_deliveries().await.unwrap();
        assert!(db.next_job(f.worker).await.unwrap().is_none());
        approve_source(db, &f).await;
        db.advance_deliveries().await.unwrap();
        let resumed = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(resumed.id, job.id);
        assert!(resumed.progress.contains("占位稿"));
        assert!(resumed.prompt.contains("定版第42帧"));
        assert!(db.next_job(f.lead).await.unwrap().is_none());
        db.checkpoint(&resumed, &submission("已按画面重核"))
            .await
            .unwrap();
        db.advance_deliveries().await.unwrap();
        db.advance_deliveries().await.unwrap();
        let review = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        assert!(review.prompt.contains("已按画面重核"));
        assert!(!review.prompt.contains("占位稿"));
        let versions: Value =
            sqlx::query_scalar("SELECT handoff_versions FROM task_submissions WHERE task_id=$1")
                .bind(task(db, &job).await.into_uuid())
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(versions["animatic"], 3);
    }
    with_db(check).await;
}

#[tokio::test]
async fn input_delivery_rechecks_an_inflight_submission_after_approval() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        delegate(db, &f, select("delivery")).await;
        let old = db.next_job(f.worker).await.unwrap().unwrap();
        approve_source(db, &f).await;
        db.checkpoint(&old, &submission("旧草稿")).await.unwrap();
        let resumed = db.next_job(f.worker).await.unwrap().unwrap();
        assert!(resumed.prompt.contains("定版第42帧"));
        assert!(resumed.progress.contains("旧草稿"));
        assert_eq!(resumed.id, old.id);
    }
    with_db(check).await;
}

#[tokio::test]
async fn input_delivery_reference_never_holds_a_submission() {
    async fn check(db: &Database) {
        let f = fixture(db).await;
        delegate(db, &f, select("reference")).await;
        let job = db.next_job(f.worker).await.unwrap().unwrap();
        assert_eq!(
            job.coordination.as_ref().unwrap()["handoff"]["inputs"][0]["required_at"],
            "reference"
        );
        db.checkpoint(&job, &submission("声音设计")).await.unwrap();
        db.advance_deliveries().await.unwrap();
        db.advance_deliveries().await.unwrap();
        let review = db.next_job(f.lead).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
    }
    with_db(check).await;
}
