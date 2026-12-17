use super::{employees::setup, with_db};
use ai_company_application::organization::OrganizationError as Error;
use ai_company_domain::approval::ApprovalId;
use ai_company_persistence::Database;
use serde_json::json;

#[tokio::test]
async fn approval_steps_are_frozen_and_ordered() {
    async fn check(db: &Database) {
        let (svc, _, _) = setup(db).await;
        let action = "position.created";
        svc.configure_policy(
            action,
            "岗位审批",
            true,
            vec!["预算".into(), "确认".into()],
            None,
        )
        .await
        .unwrap();
        assert!(matches!(
            svc.create_position("不允许", vec![]).await,
            Err(Error::ApprovalRequired)
        ));
        let app = svc
            .submit_approval(
                action,
                "新岗位",
                "研发",
                json!({"title":"开发","responsibilities":[]}),
            )
            .await
            .unwrap();
        let id: ApprovalId = app["id"].as_str().unwrap().parse().unwrap();
        svc.configure_policy(action, "简化", false, vec!["确认".into()], Some(1))
            .await
            .unwrap();
        let second = svc.review_approval(id, 1, true, "同意").await.unwrap();
        assert_eq!(second["step"], 2);
        assert_eq!(second["status"], "pending");
        assert_eq!(second["steps"][0]["decision"], "approve");
        assert_eq!(second["policy_snapshot"]["version"], 1);
        let rejected = svc.review_approval(id, 2, false, "暂缓").await.unwrap();
        assert_eq!(rejected["status"], "rejected");
        assert_eq!(rejected["events"].as_array().unwrap().len(), 3);
        assert!(matches!(
            svc.review_approval(id, 3, true, "").await,
            Err(Error::InvalidTransition)
        ));
    }
    with_db(check).await;
}
#[tokio::test]
async fn approval_execution_is_atomic_and_single_use() {
    async fn check(db: &Database) {
        let (svc, _, _) = setup(db).await;
        let action = "position.created";
        svc.configure_policy(action, "岗位", true, vec!["确认".into()], None)
            .await
            .unwrap();
        let app = svc
            .submit_approval(action, "增加岗位", "需要", json!({"title":"审核员"}))
            .await
            .unwrap();
        let id = app["id"].as_str().unwrap().parse().unwrap();
        assert!(matches!(
            svc.execute_approval(id, 1).await,
            Err(Error::InvalidTransition)
        ));
        svc.review_approval(id, 1, true, "确认").await.unwrap();
        let gate = tokio::sync::Barrier::new(2);
        let run = async || {
            gate.wait().await;
            svc.execute_approval(id, 2).await
        };
        let (left, right) = tokio::join!(run(), run());
        assert_ne!(left.is_ok(), right.is_ok());
        let done = left.or(right).unwrap();
        assert_eq!(done["status"], "executed");
        assert_eq!(done["result"]["title"], "审核员");
        assert!(matches!(
            svc.execute_approval(id, 4).await,
            Err(Error::InvalidTransition)
        ));
        assert_eq!(svc.positions().await.unwrap().len(), 2);
    }
    with_db(check).await;
}
#[tokio::test]
async fn approval_hire_rolls_back_partial_writes_and_can_retry() {
    async fn check(db: &Database) {
        let (svc, job, root) = setup(db).await;
        let action = "agent.hired";
        svc.configure_policy(action, "招聘", true, vec!["审核".into()], None)
            .await
            .unwrap();
        let payload = json!({"name":"员工","assignment":{"department_id":job.department_id.to_string(),
           "position_id":job.position_id.to_string(),"manager_employment_id":root.to_string()}});
        let app = svc
            .submit_approval(action, "招聘", "项目需要", payload)
            .await
            .unwrap();
        let id = app["id"].as_str().unwrap().parse().unwrap();
        svc.review_approval(id, 1, true, "同意").await.unwrap();
        sqlx::query("ALTER TABLE audit_records ADD CONSTRAINT reject_hire CHECK(action <> 'agent.hired') NOT VALID").execute(db.pool()).await.unwrap();
        let failed = svc.execute_approval(id, 2).await.unwrap();
        assert_eq!(failed["status"], "failed");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM agents")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 1);
        sqlx::query("ALTER TABLE audit_records DROP CONSTRAINT reject_hire")
            .execute(db.pool())
            .await
            .unwrap();
        let done = svc.execute_approval(id, 4).await.unwrap();
        assert_eq!(done["status"], "executed");
        assert_eq!(done["events"].as_array().unwrap().len(), 6);
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM agents")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 2);
    }
    with_db(check).await;
}
