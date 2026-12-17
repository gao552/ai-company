use super::with_db;
use ai_company_api::management;
use ai_company_persistence::Database;
use axum::{
    body::{to_bytes, Body},
    http::Request,
    Router,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

struct Client {
    app: Router,
    token: String,
}

impl Client {
    async fn request(
        &self,
        method: &str,
        path: &str,
        key: &str,
        version: Option<i32>,
        data: Value,
        status: u16,
    ) -> Value {
        let mut req = Request::builder()
            .method(method)
            .uri(format!("/v1/{path}"))
            .header("content-type", "application/json");
        if !self.token.is_empty() {
            req = req.header("authorization", format!("Bearer {}", self.token));
        }
        if !key.is_empty() {
            req = req.header("idempotency-key", key);
        }
        if let Some(v) = version {
            req = req.header("if-match", format!(r#""{v}""#));
        }
        let response = self
            .app
            .clone()
            .oneshot(req.body(Body::from(data.to_string())).unwrap())
            .await
            .unwrap();
        let actual = response.status().as_u16();
        let request_id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(actual, status, "{method} {path}: {body}");
        assert!(!body.to_string().contains("secret_hash"));
        assert!(self.token.is_empty() || !body.to_string().contains(&self.token));
        if status >= 400 {
            assert_eq!(body["error"]["request_id"], request_id);
        }
        body
    }
    async fn post(&self, path: &str, key: &str, data: Value) -> Value {
        self.request("POST", path, key, None, data, 200).await
    }
    async fn get(&self, path: &str) -> Value {
        self.request("GET", path, "", None, Value::Null, 200).await
    }
}

#[tokio::test]
async fn authenticated_routes_and_idempotent_writes() {
    async fn check(db: &Database) {
        let mut c = Client {
            app: management(Arc::new(db.clone())),
            token: String::new(),
        };
        c.request("GET", "company", "", None, Value::Null, 401)
            .await;
        c.token = db.init_owner("owner").await.unwrap();
        let init = json!({"name":"公司","root_name":"总部"});
        c.request("POST", "company", "", None, init.clone(), 400)
            .await;
        c.request(
            "POST",
            "company",
            "fake",
            None,
            json!({"name":"公司","root_name":"总部","owner_id":"forged"}),
            422,
        )
        .await;
        let barrier = tokio::sync::Barrier::new(2);
        let create = async || {
            barrier.wait().await;
            c.post("company", "init", init.clone()).await
        };
        let (a, b) = tokio::join!(create(), create());
        assert_eq!(a, b);
        assert_eq!(c.get("company").await, a["company"]);
        let conflict = c
            .request(
                "POST",
                "company",
                "init",
                None,
                json!({"name":"其他","root_name":"总部"}),
                409,
            )
            .await;
        assert_eq!(conflict["error"]["code"], "IDEMPOTENCY_KEY_CONFLICT");
        let dep = c
            .post(
                "departments",
                "dept",
                json!({"name":"技术","parent_id":a["root_department"]["id"]}),
            )
            .await;
        let path = format!("departments/{}", dep["id"].as_str().unwrap());
        let patch = json!({"name":"研发"});
        c.request("PATCH", &path, "edit", None, patch.clone(), 428)
            .await;
        let edited = c
            .request("PATCH", &path, "edit", Some(1), patch.clone(), 200)
            .await;
        assert_eq!(edited["version"], 2);
        assert_eq!(
            c.request("PATCH", &path, "edit", Some(1), patch.clone(), 200)
                .await,
            edited
        );
        c.request("PATCH", &path, "stale", Some(1), patch, 412)
            .await;
        let p = c.post("positions", "role", json!({"title":"经理"})).await;
        let assignment = json!({"position_id":p["id"],"department_id":a["root_department"]["id"]});
        let boss = c
            .post(
                "agents",
                "hire",
                json!({"name":"甲","assignment":assignment}),
            )
            .await;
        let other=c.post("agents","employee",json!({"name":"乙","assignment":{"department_id":dep["id"],"position_id":p["id"],"manager_employment_id":boss["current"]["id"]}})).await;
        let id = other["current"]["id"].as_str().unwrap();
        let agent = other["agent"]["id"].as_str().unwrap();
        assert_eq!(c.get(&format!("agents/{agent}")).await, other);
        assert_eq!(
            c.get(&format!("employments/{id}/reporting-chain")).await[0],
            boss["current"]
        );
        assert_eq!(
            c.get("org-chart").await["root_leader_id"],
            boss["current"]["id"]
        );
        let chart = c.get("org-chart").await;
        let child = &chart["department_tree"]["children"][0];
        assert_eq!(child["member_employment_ids"], json!([id]));
        assert_eq!(child["active_count"], 1);
        assert_eq!(chart["agents"].as_array().unwrap().len(), 2);
        assert_eq!(chart["positions"][0], p);
        assert_eq!(
            chart["direct_reports"][boss["current"]["id"].as_str().unwrap()],
            json!([id])
        );
        let leader = format!("{path}/leader");
        c.request(
            "PUT",
            &leader,
            "lead",
            Some(2),
            json!({"leader_employment_id":id}),
            200,
        )
        .await;
        c.request("PUT", &leader, "invalid", Some(3), json!({}), 422)
            .await;
        c.request(
            "PUT",
            &leader,
            "clear",
            Some(3),
            json!({"leader_employment_id":null}),
            200,
        )
        .await;
        for (i, action) in ["suspend", "resume", "end"].iter().enumerate() {
            c.request(
                "POST",
                &format!("employments/{id}/{action}"),
                action,
                Some(i as i32 + 1),
                Value::Null,
                200,
            )
            .await;
        }
        assert!(c.get(&format!("agents/{agent}")).await["current"].is_null());
        let overview = c.get("company/overview").await;
        assert_eq!(
            overview,
            json!({"company_name":"公司","department_count":2,"position_count":1,"employee_count":1,
           "active_employees":1,"suspended_employees":0,"ended_employments":1,"pending_approvals":0,"root_leader":"甲"})
        );
        let audit = c.get("audit-records?limit=100").await;
        assert_eq!(audit.as_array().unwrap().len(), 11);
        assert_eq!(audit[0]["action"], "employment.ended");
        assert_eq!(audit[0]["actor"]["id"], a["company"]["owner_id"]);
        c.app = management(Arc::new(db.clone()));
        assert_eq!(c.post("company", "init", init).await, a);
        db.revoke_owner_tokens().await.unwrap();
        c.request("GET", "audit-records", "", None, Value::Null, 401)
            .await;
    }
    with_db(check).await;
}

#[tokio::test]
async fn expired_disabled_and_nonowner_tokens_are_rejected() {
    async fn check(db: &Database) {
        let c = Client {
            app: management(Arc::new(db.clone())),
            token: db.init_owner("owner").await.unwrap(),
        };
        sqlx::query("UPDATE human_principals SET is_owner=false")
            .execute(db.pool())
            .await
            .unwrap();
        c.request(
            "POST",
            "company",
            "nonowner",
            None,
            json!({"name":"x","root_name":"root"}),
            403,
        )
        .await;
        sqlx::query("UPDATE human_principals SET is_owner=true,status='disabled'")
            .execute(db.pool())
            .await
            .unwrap();
        c.request("GET", "company", "", None, Value::Null, 401)
            .await;
        sqlx::query("UPDATE human_principals SET status='active'")
            .execute(db.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE human_credentials SET expires_at=now()")
            .execute(db.pool())
            .await
            .unwrap();
        c.request("GET", "company", "", None, Value::Null, 401)
            .await;
    }
    with_db(check).await;
}
#[tokio::test]
async fn approval_api_enforces_authority_snapshots_and_replay() {
    async fn check(db: &Database) {
        let c = Client {
            app: management(Arc::new(db.clone())),
            token: db.init_owner("所有者").await.unwrap(),
        };
        c.post("company", "init", json!({"name":"公司","root_name":"总部"}))
            .await;
        let policy = json!({"action":"position.created","name":"岗位","required":true,"steps":["负责人确认"]});
        c.post("approval-policies", "policy", policy).await;
        assert_eq!(c.get("approval-policies").await[0]["version"], 1);
        let payload = json!({"title":"研发"});
        let forbidden = c
            .request("POST", "positions", "direct", None, payload.clone(), 409)
            .await;
        assert_eq!(forbidden["error"]["code"], "APPROVAL_REQUIRED");
        assert_eq!(c.get("positions").await, json!([]));
        let request = json!({"title":"新增岗位","action":"position.created","reason":"组建团队","payload":payload});
        let mut forged = request.clone();
        forged["applicant_id"] = json!("fake");
        c.request("POST", "approvals", "fake", None, forged, 422)
            .await;
        let submitted = c.post("approvals", "create", request.clone()).await;
        let url = format!("approvals/{}", submitted["id"].as_str().unwrap());
        assert_eq!(
            c.get("approvals?status=pending").await[0]["id"],
            submitted["id"]
        );
        let execute = format!("{url}/execute");
        c.request("POST", &execute, "early", Some(1), json!({}), 409)
            .await;
        let approve = format!("{url}/approve");
        c.request("POST", &approve, "missing", None, json!({}), 428)
            .await;
        let ok = c
            .request(
                "POST",
                &approve,
                "yes",
                Some(1),
                json!({"comment":"批准"}),
                200,
            )
            .await;
        assert_eq!(ok["status"], "approved");
        c.request(
            "POST",
            &execute,
            "rewrite",
            Some(2),
            json!({"title":"篡改"}),
            422,
        )
        .await;
        let done = c
            .request("POST", &execute, "exec", Some(2), json!({}), 200)
            .await;
        assert_eq!(done["status"], "executed");
        assert_eq!(
            done,
            c.request("POST", &execute, "exec", Some(2), json!({}), 200)
                .await
        );
        c.request("POST", &execute, "again", Some(4), json!({}), 409)
            .await;
        assert_eq!(c.get(&url).await, done);
        assert_eq!(c.get("positions").await.as_array().unwrap().len(), 1);
        for (verb, state) in [
            ("withdraw", "withdrawn"),
            ("cancel", "cancelled"),
            ("reject", "rejected"),
        ] {
            let pending = c.post("approvals", verb, request.clone()).await;
            let path = format!("approvals/{}/{}", pending["id"].as_str().unwrap(), verb);
            let closed = c
                .request("POST", &path, state, Some(1), json!({}), 200)
                .await;
            assert_eq!(closed["status"], state);
        }
        sqlx::query("UPDATE human_principals SET is_owner=false")
            .execute(db.pool())
            .await
            .unwrap();
        c.request("GET", &url, "", None, Value::Null, 403).await;
        c.request("POST", &approve, "denied", Some(1), json!({}), 403)
            .await;
    }
    with_db(check).await;
}
