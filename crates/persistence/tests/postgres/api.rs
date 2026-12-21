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
            .uri(if path.starts_with('/') {
                path.to_owned()
            } else {
                format!("/v1/{path}")
            })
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

#[tokio::test]
async fn employee_harness_round_trip() {
    async fn check(db: &Database) {
        let store = Arc::new(db.clone());
        let app = management(store.clone())
            .merge(ai_company_api::employee_tools(store.clone()))
            .merge(ai_company_api::owner_tasks(store));
        let owner = Client {
            app: app.clone(),
            token: db.init_owner("owner").await.unwrap(),
        };
        let org = owner
            .post(
                "company",
                "init",
                json!({"name":"Company","root_name":"HQ"}),
            )
            .await;
        let pos = owner
            .post("positions", "role", json!({"title":"staff"}))
            .await;
        let mut ids = vec![];
        let mut clients = vec![];
        for (name, manager) in [
            ("boss", None),
            ("a", Some(0usize)),
            ("b", Some(0)),
            ("c", Some(1)),
        ] {
            let manager = manager.map(|i| &ids[i]);
            let hire=owner.post("agents",name,json!({"name":name,"assignment":{"department_id":org["root_department"]["id"],"position_id":pos["id"],"manager_employment_id":manager}})).await;
            let id = hire["current"]["id"].as_str().unwrap().to_owned();
            let path = format!("employments/{id}/tokens");
            let key = format!("issue-{name}");
            let issued = owner.post(&path, &key, json!({})).await;
            let replay = owner.post(&path, &key, json!({})).await;
            assert_eq!(replay["already_issued"], true);
            assert!(replay.get("token").is_none());
            clients.push(Client {
                app: app.clone(),
                token: issued["token"].as_str().unwrap().to_owned(),
            });
            ids.push(id);
        }
        let leaks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM api_idempotency_keys WHERE response_body ? 'token'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(leaks, 0);
        let lead = &clients[0];
        let a = &clients[1];
        let b = &clients[2];
        let plans = "/employee/v1/plans";
        let draft = json!({"request_id":uuid::Uuid::new_v4(),"title":"提醒本人","due_at":"2020-01-01T00:00:00Z"});
        let personal = lead.post(plans, "", draft.clone()).await;
        assert_eq!(lead.post(plans, "", draft.clone()).await, personal);
        let mut changed = draft;
        changed["title"] = json!("不同内容");
        lead.request("POST", plans, "", None, changed, 409).await;
        db.advance_plans().await.unwrap();
        assert_eq!(lead.get(plans).await[0]["state"], "due");
        assert_eq!(a.get(plans).await, json!([]));
        let id = personal["id"].as_str().unwrap();
        a.request(
            "POST",
            &format!("{plans}/{id}/cancel"),
            "",
            None,
            json!({}),
            404,
        )
        .await;
        lead.post(
            &format!("{plans}/{id}/complete"),
            "",
            json!({"note":"已记录"}),
        )
        .await;
        assert_eq!(lead.get(plans).await[0]["note"], "已记录");
        assert!(
            ai_company_application::runtime::RuntimeStore::ready_agents(db)
                .await
                .unwrap()
                .is_empty()
        );
        let calendar = "/employee/v1/meetings";
        let invite = lead
            .post(
                calendar,
                "",
                json!({"topic":"同步","kind":"coordination","invitees":[ids[1]],
            "starts_at":"2040-01-01T00:00:00+08:00","ends_at":"2040-01-01T00:15:00+08:00"}),
            )
            .await;
        let meeting = format!("{calendar}/{}", invite["id"].as_str().unwrap());
        assert_eq!(a.get(calendar).await[0]["id"], invite["id"]);
        assert_eq!(b.get(calendar).await, json!([]));
        a.post(&format!("{meeting}/accept"), "", json!({})).await;
        assert_eq!(
            lead.get(calendar).await[0]["accepted"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        a.request(
            "POST",
            &format!("{meeting}/cancel"),
            "",
            None,
            json!({}),
            403,
        )
        .await;
        lead.post(&format!("{meeting}/cancel"), "", json!({})).await;
        assert_eq!(a.get(calendar).await, json!([]));
        let proposal =
            |i: usize| json!({"candidate":ids[i],"objective":"build","criteria":"tested"});
        let create = || owner.post("/owner/v1/tasks", "main", proposal(0));
        let (task, replay) = tokio::join!(create(), create());
        assert_eq!(task, replay);
        owner
            .request("POST", "/owner/v1/tasks", "main", None, proposal(1), 409)
            .await;
        let root = format!("/employee/v1/tasks/{}", task["id"].as_str().unwrap());
        lead.post(&format!("{root}/accept"), "", json!({"expected":1}))
            .await;
        lead.post(
            &format!("{root}/kickoff"),
            "",
            json!({"expected":2,"minutes":"plan"}),
        )
        .await;
        let split = format!("{root}/subtasks");
        lead.request("POST", &split, "child", None, proposal(3), 403)
            .await;
        let child = lead.post(&split, "child", proposal(1)).await;
        assert_eq!(child, lead.post(&split, "child", proposal(1)).await);
        let sub = format!("/employee/v1/tasks/{}", child["id"].as_str().unwrap());
        a.post(
            &format!("{sub}/decline"),
            "",
            json!({"expected":1,"reason":"busy"}),
        )
        .await;
        let mut revise = proposal(3);
        revise["expected"] = json!(2);
        lead.request(
            "POST",
            &format!("{sub}/revise"),
            "",
            None,
            revise.clone(),
            403,
        )
        .await;
        revise["candidate"] = json!(ids[2]);
        lead.post(&format!("{sub}/revise"), "", revise).await;
        b.post(&format!("{sub}/accept"), "", json!({"expected":3}))
            .await;
        lead.post(
            &format!("{sub}/offer-transfer"),
            "",
            json!({"expected":4,"candidate":ids[1]}),
        )
        .await;
        lead.post(&format!("{sub}/cancel-transfer"), "", json!({"expected":5}))
            .await;
        b.post(
            &format!("{sub}/submit"),
            "",
            json!({"expected":6,"delivery":"done"}),
        )
        .await;
        lead.post(
            &format!("{sub}/review"),
            "",
            json!({"expected":7,"decision":"approve","reason":"子任务已核对"}),
        )
        .await;
        assert_eq!(
            b.get(&format!("{sub}/history")).await[7]["note"],
            "子任务已核对"
        );
        lead.post(
            &format!("{root}/submit"),
            "",
            json!({"expected":3,"delivery":"done"}),
        )
        .await;
        let result = owner
            .post(
                &format!("/owner/v1/tasks/{}/review", task["id"].as_str().unwrap()),
                "",
                json!({"expected":4,"decision":"approve","reason":"整体验收通过"}),
            )
            .await;
        assert_eq!(result["state"], "completed");
        assert_eq!(
            lead.get(&format!("{root}/history")).await[4]["note"],
            "整体验收通过"
        );
        let draft = json!({"role_title":"dev","skills_required":"Rust","reason":"help","responsibilities":"维护服务"});
        let req = || lead.post("/employee/v1/hiring-requests", "hire", draft.clone());
        assert_eq!(req().await, req().await);
        assert_eq!(req().await["responsibilities"], "维护服务");
        assert_eq!(
            owner.get("hiring-requests").await.as_array().unwrap().len(),
            1
        );
        owner
            .post(
                &format!("employments/{}/tokens/revoke", ids[0]),
                "revoke",
                json!({}),
            )
            .await;
        lead.request("GET", "/employee/v1/me", "", None, Value::Null, 401)
            .await;
        let audits:i64=sqlx::query_scalar("SELECT count(*) FROM audit_records WHERE action IN ('employee_token.issued','employee_token.revoked')").fetch_one(db.pool()).await.unwrap();
        assert_eq!(audits, 5);
    }
    with_db(check).await;
}

#[tokio::test]
async fn immutable_requirement_versions_and_manual_brief_scope() {
    async fn check(db: &Database) {
        let store = Arc::new(db.clone());
        let app = management(store.clone())
            .merge(ai_company_api::employee_tools(store.clone()))
            .merge(ai_company_api::owner_tasks(store));
        let owner = Client {
            app: app.clone(),
            token: db.init_owner("owner").await.unwrap(),
        };
        let org = owner
            .post(
                "company",
                "init",
                json!({"name":"Company","root_name":"HQ"}),
            )
            .await;
        let pos = owner
            .post("positions", "role", json!({"title":"staff"}))
            .await;
        let hire = async |key: &str, manager: Value| {
            let hire=owner.post("agents",key,json!({"name":key,"assignment":{"department_id":org["root_department"]["id"],"position_id":pos["id"],"manager_employment_id":manager}})).await;
            let id = hire["current"]["id"].as_str().unwrap().to_owned();
            let issued = owner
                .post(
                    &format!("employments/{id}/tokens"),
                    &format!("token-{key}"),
                    json!({}),
                )
                .await;
            (
                id,
                Client {
                    app: app.clone(),
                    token: issued["token"].as_str().unwrap().to_owned(),
                },
            )
        };
        let (boss, lead) = hire("boss", Value::Null).await;
        let (worker, member) = hire("member", json!(boss)).await;
        let uid = uuid::Uuid::new_v4();
        let publish = async |v: i32, text: &str, expected: u16| {
            owner.request("PUT",&format!("/owner/v1/requirements/{uid}/versions/{v}"),"",None,
            json!({"content":"画飞机，求整数","fragments":[{"key":"art","text":text},{"key":"math","text":"求整数"}]}),expected).await
        };
        publish(1, "编造", 422).await;
        publish(2, "画飞机", 412).await;
        let source = publish(1, "画飞机", 200).await;
        publish(1, "画飞机", 200).await;
        publish(1, "飞机", 412).await;
        publish(2, "飞机", 200).await;
        let mut proposal = json!({"candidate":boss,"objective":"部门任务","criteria":"双方验收",
            "brief":{"source":source,"refs":["art"],"outputs":["作品"]}});
        let task = owner
            .post("/owner/v1/tasks", "root", proposal.clone())
            .await;
        proposal["brief"]["refs"] = json!(["math"]);
        owner
            .request("POST", "/owner/v1/tasks", "root", None, proposal, 409)
            .await;
        let path = format!("/employee/v1/tasks/{}", task["id"].as_str().unwrap());
        lead.post(&format!("{path}/accept"), "", json!({"expected":1}))
            .await;
        lead.post(
            &format!("{path}/kickoff"),
            "",
            json!({"expected":2,"minutes":"会议"}),
        )
        .await;
        let split = format!("{path}/subtasks");
        let mut child = json!({"candidate":worker,"objective":"绘图","criteria":"画面清晰"});
        lead.request("POST", &split, "", None, child.clone(), 422)
            .await;
        child["brief"] = json!({"refs":["math"],"outputs":["作品"]});
        lead.request("POST", &split, "", None, child.clone(), 422)
            .await;
        child["brief"] = json!({"source":source,"refs":["art"],"outputs":["作品"]});
        lead.request("POST", &split, "", None, child.clone(), 422)
            .await;
        child["brief"] = json!({"refs":["art"],"outputs":["作品"]});
        let mut copied = child.clone();
        copied["criteria"] = json!("还要求整数");
        lead.request("POST", &split, "sub", None, copied, 422).await;
        let sub = lead.post(&split, "sub", child).await;
        let brief = member
            .get(&format!(
                "/employee/v1/tasks/{}/brief",
                sub["id"].as_str().unwrap()
            ))
            .await;
        assert_eq!(brief["inputs"], json!([{"key":"art","text":"画飞机"}]));
        let path_sub = format!("/employee/v1/tasks/{}", sub["id"].as_str().unwrap());
        member
            .post(&format!("{path_sub}/accept"), "", json!({"expected":1}))
            .await;
        let execute = format!("{path_sub}/execute");
        let start = || member.post(&execute, "", json!({}));
        let (run, replay) = tokio::join!(start(), start());
        assert_eq!(run, replay);
        let job = run["job_id"].as_str().unwrap();
        let files = format!("{path_sub}/work-files");
        assert_eq!(member.get(&files).await[0]["state"], "ready");
        assert_eq!(lead.get(&files).await, json!([]));
        let pause = format!("/employee/v1/jobs/{job}/pause");
        lead.request("POST", &pause, "", None, json!({}), 412).await;
        member.post(&pause, "", json!({})).await;
        assert_eq!(member.get(&files).await[0]["state"], "waiting");
        member
            .post(&format!("/employee/v1/jobs/{job}/resume"), "", json!({}))
            .await;
        assert_eq!(member.get(&files).await[0]["state"], "ready");
        member
            .post(
                &format!("{path_sub}/submit"),
                "",
                json!({"expected":2,"delivery":"成果"}),
            )
            .await;
        assert_eq!(member.get(&files).await, json!([]));
        member
            .request("POST", &execute, "", None, json!({}), 412)
            .await;
        assert_eq!(brief["source"], source);
        member
            .request("GET", &format!("{path}/brief"), "", None, Value::Null, 404)
            .await;
    }
    with_db(check).await;
}

#[tokio::test]
async fn inspection_access_requires_the_current_manager_and_an_opened_version() {
    use super::input_reminders::{approve_source, delegate, fixture};
    use ai_company_application::employee::EmployeeCredentialStore;
    async fn check(db: &Database) {
        let f = fixture(db).await;
        approve_source(db, &f).await;
        delegate(db, &f, json!([{"name":"animatic","required_at":"execute"}])).await;
        let client = async |actor| Client {
            app: ai_company_api::employee_tools(Arc::new(db.clone())),
            token: db.issue_employee_token(f.owner, actor, 3600).await.unwrap(),
        };
        let worker = client(f.staff).await;
        let manager = client(f.plan.employment).await;
        let outsider = client(f.publisher).await;
        let directory = "/employee/v1/inspections";
        let list = manager.get(directory).await;
        let task = &list["tasks"][0]["task_id"];
        assert!(task.is_string());
        assert_eq!(outsider.get(directory).await["tasks"], json!([]));
        let work = worker.get("/employee/v1/work").await;
        let path = format!("/employee/v1/work/{}", work["id"].as_str().unwrap());
        let mut reply = json!({"step":work["step"],"decision":{
            "action":"show_progress","outputs":{"mix":{"workspace":"private.wav"}},"progress":"个人进度"
        }});
        worker
            .request("POST", &path, "", None, reply.clone(), 422)
            .await;
        reply["decision"]["outputs"]["mix"] = json!("第一版");
        worker.post(&path, "", reply.clone()).await;
        let open = json!({"task_id":task});
        let first = manager.post(directory, "", open.clone()).await;
        assert_eq!(first["outputs"]["mix"], "第一版");
        assert!(!first.to_string().contains("个人进度"));
        let feedback = format!(
            "{directory}/{}/feedback",
            first["inspection"].as_str().unwrap()
        );
        reply["step"] = worker.get("/employee/v1/work").await["step"].clone();
        reply["decision"]["outputs"]["mix"] = json!("修改版");
        worker.post(&path, "", reply).await;
        let second = manager.post(directory, "", open.clone()).await;
        assert_eq!(second["version"], 2);
        assert_eq!(second["outputs"]["mix"], "修改版");
        let old = manager
            .post(
                directory,
                "",
                json!({"task_id":task,"snapshot":first["snapshot"]}),
            )
            .await;
        assert_eq!(old["outputs"]["mix"], "第一版");
        let note = json!({"feedback":"开场可以放慢一点"});
        outsider
            .request("POST", directory, "", None, open, 409)
            .await;
        outsider
            .request("POST", &feedback, "", None, note.clone(), 409)
            .await;
        manager
            .request("POST", &feedback, "", None, json!({"feedback":"  "}), 422)
            .await;
        manager.post(&feedback, "", note.clone()).await;
        manager
            .request("POST", &feedback, "", None, note, 409)
            .await;
        let resumed = worker.get("/employee/v1/work").await;
        assert_eq!(resumed["id"], work["id"]);
        assert_eq!(
            resumed["coordination"]["inspection"]["feedback"][0]["snapshot"],
            first["snapshot"]
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn introduction_is_self_authored_and_follows_the_person() {
    use super::employees::{profile, setup};
    use ai_company_application::{
        employee::{EmployeeCredentialStore, EmployeeToolError},
        organization::Assignment,
        work_profile::ProfileStore,
    };
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let assignment = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (agent, first) = org.hire(profile("张三"), assignment).await.unwrap();
        let id = first.snapshot().id;
        let owner = org.company().await.unwrap().owner_id;
        let me = Client {
            app: ai_company_api::employee_tools(Arc::new(db.clone())),
            token: db.issue_employee_token(owner, id, 3600).await.unwrap(),
        };
        let path = "/employee/v1/me/introduction";
        let update = async |body, status| me.request("PUT", path, "", None, body, status).await;
        let initial = me.get("/employee/v1/me").await;
        assert_eq!(initial["introduction_version"], 0);
        assert_eq!(initial["introduction"], "");
        let draft = json!({"expected":0, "introduction":"  Blender 建模  "});
        let mut forged = draft.clone();
        forged["employment_id"] = json!(boss.into_uuid());
        update(forged, 422).await;
        update(json!({"expected":0,"introduction":"灯".repeat(321)}), 422).await;
        update(json!({"expected":1,"introduction":"提前覆盖"}), 409).await;
        assert_eq!(update(draft.clone(), 200).await["introduction_version"], 1);
        update(draft, 409).await;
        assert_eq!(
            me.get("/employee/v1/me").await["introduction"],
            "Blender 建模"
        );
        assert_eq!(db.work_profile(boss).await.unwrap()["introduction"], "");
        assert_eq!(org.employee(agent.id).await.unwrap().agent, agent);

        org.end_employment(id, 1).await.unwrap();
        let current = org
            .rehire(agent.id, assignment)
            .await
            .unwrap()
            .snapshot()
            .id;
        update(json!({"expected":1,"introduction":"旧凭证"}), 401).await;
        assert!(db.update_introduction(id, 1, "旧任职").await.is_err());
        assert_eq!(
            db.work_profile(current).await.unwrap()["introduction"],
            "Blender 建模"
        );
        let revisions = tokio::join!(
            db.update_introduction(current, 1, "灯光"),
            db.update_introduction(current, 1, "外观")
        );
        assert!(matches!(
            revisions,
            (Ok(2), Err(EmployeeToolError::Conflict)) | (Err(EmployeeToolError::Conflict), Ok(2))
        ));
        assert_eq!(db.update_introduction(current, 2, "").await.unwrap(), 3);
        assert!(db.update_introduction(current, 0, "旧草稿").await.is_err());
        let cleared = db.work_profile(current).await.unwrap();
        assert_eq!(cleared["introduction_version"], 3);
        assert_eq!(cleared["introduction"], "");
        let audit: Vec<Value> = sqlx::query_scalar(
            "SELECT after FROM audit_records WHERE action='introduction.update'
             AND actor_agent_id=$1 AND target_id=$1 ORDER BY (after->>'version')::int",
        )
        .bind(agent.id.into_uuid())
        .fetch_all(db.pool())
        .await
        .unwrap();
        assert_eq!(
            audit,
            [
                json!({"version":1}),
                json!({"version":2}),
                json!({"version":3})
            ]
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn duties_and_initiative_use_different_scopes() {
    async fn check(db: &Database) {
        let store = Arc::new(db.clone());
        let app = management(store.clone())
            .merge(ai_company_api::employee_tools(store.clone()))
            .merge(ai_company_api::owner_tasks(store));
        let owner = Client {
            app: app.clone(),
            token: db.init_owner("owner").await.unwrap(),
        };
        let org = owner
            .post("company", "init", json!({"name":"Office","root_name":"HQ"}))
            .await;
        let role = owner
            .post(
                "positions",
                "role",
                json!({"title":"analyst","responsibilities":["organize facts"]}),
            )
            .await;
        let other = owner
            .post("positions", "other", json!({"title":"operator"}))
            .await;
        let mut staff = vec![];
        let mut lead = None;
        for (name, position) in [("head", &role), ("one", &role), ("two", &other)] {
            let hire=owner.post("agents",name,json!({"name":name,"personality":format!("private-{name}"),"assignment":{
            "department_id":org["root_department"]["id"],"position_id":position["id"],"manager_employment_id":lead}})).await;
            let id = hire["current"]["id"].as_str().unwrap().to_owned();
            if lead.is_none() {
                lead = Some(id.clone());
            }
            let token = owner
                .post(
                    &format!("employments/{id}/tokens"),
                    &format!("token-{name}"),
                    json!({}),
                )
                .await;
            staff.push(Client {
                app: app.clone(),
                token: token["token"].as_str().unwrap().into(),
            });
        }
        let lead = lead.unwrap();
        let path = format!("/owner/v1/employments/{lead}/work-profile");
        let profile = staff[0].get("/employee/v1/me").await;
        assert_eq!(profile["direct_reports"], 2);
        assert_eq!(profile["responsibilities"][0], "organize facts");
        let input = json!({"position_id":role["id"],
        "duty":{"version":0,"cadence":"daily","local_time":"00:00","automatic":true,"description":"prepare summary"},
        "initiative":{"version":0,"cadence":"daily","local_time":"00:00","automatic":true,"description":"likes to explore"}});
        let profile = owner
            .request("PUT", &path, "", None, input.clone(), 200)
            .await;
        assert_eq!(profile["initiative"]["version"], 1);
        owner
            .request("PUT", &path, "", None, input.clone(), 409)
            .await;
        let peer = staff[1].get("/employee/v1/me").await;
        assert_eq!(peer["duty"]["description"], "prepare summary");
        assert_eq!(peer["initiative"]["cadence"], "off");
        assert!(!peer.to_string().contains("private-head"));
        assert_eq!(
            staff[2].get("/employee/v1/me").await["duty"]["cadence"],
            "off"
        );
        let (a, b) = tokio::join!(db.advance_plans(), db.advance_plans());
        a.unwrap();
        b.unwrap();
        let work = "/employee/v1/work";
        assert_eq!(staff[2].get(work).await, Value::Null);
        for member in &staff[..2] {
            let job = member.get(work).await;
            assert_eq!(job["assignment"]["source"], "duty");
            assert_eq!(job["assignment"]["title"], "prepare summary");
            let plan_id = job["assignment"]["plan_id"].as_str().unwrap();
            for action in ["cancel", "idle"] {
                member
                    .request(
                        "POST",
                        &format!("/employee/v1/plans/{plan_id}/{action}"),
                        "",
                        None,
                        json!({}),
                        403,
                    )
                    .await;
            }
            assert!(!job["actions"].as_array().unwrap().contains(&json!("idle")));
            let reply = format!("{work}/{}", job["id"].as_str().unwrap());
            member
                .request(
                    "POST",
                    &reply,
                    "",
                    None,
                    json!({"step":0,"decision":{"action":"idle"}}),
                    422,
                )
                .await;
            member
                .post(
                    &reply,
                    "",
                    json!({"step":0,"decision":{"action":"done","progress":"written"}}),
                )
                .await;
        }
        db.advance_plans().await.unwrap();
        let opt = staff[0].get(work).await;
        assert_eq!(opt["assignment"]["source"], "initiative");
        assert_eq!(
            opt["coordination"]["my_profile"]["initiative"]["description"],
            "likes to explore"
        );
        assert_eq!(opt["assignment"]["previous_note"], Value::Null);
        assert_eq!(staff[1].get(work).await, Value::Null);
        // An unused slot expires overnight. It doesn't become work owed today.
        sqlx::query("UPDATE employee_plans SET plan_day=plan_day-1 WHERE closed_at IS NULL")
            .execute(db.pool())
            .await
            .unwrap();
        db.advance_plans().await.unwrap();
        let today = staff[0].get(work).await;
        assert_ne!(today["id"], opt["id"]);
        assert_eq!(today["assignment"]["source"], "initiative");
        // Work that arrives after the optional slot was queued takes precedence.
        let alarm = staff[0]
            .post(
                "/employee/v1/plans",
                "",
                json!({
                    "request_id":uuid::Uuid::new_v4(),"title":"Check handoff",
                    "due_at":"2001-01-01T00:00:00Z","automatic":true
                }),
            )
            .await;
        db.advance_plans().await.unwrap();
        assert_eq!(
            staff[0].get(work).await["assignment"]["plan_id"],
            alarm["id"]
        );
        staff[0]
            .post(
                &format!(
                    "/employee/v1/plans/{}/complete",
                    alarm["id"].as_str().unwrap()
                ),
                "",
                json!({}),
            )
            .await;
        assert_eq!(staff[0].get(work).await["id"], today["id"]);
        let reply = format!("{work}/{}", today["id"].as_str().unwrap());
        let idle = json!({"step":0,"decision":{"action":"idle"}});
        staff[1]
            .request("POST", &reply, "", None, idle.clone(), 409)
            .await;
        staff[0].post(&reply, "", idle.clone()).await;
        staff[0].request("POST", &reply, "", None, idle, 409).await;
        db.advance_plans().await.unwrap();
        assert_eq!(staff[0].get(work).await, Value::Null);
        let plans = staff[0].get("/employee/v1/plans").await;
        let plans = plans.as_array().unwrap();
        assert_eq!(plans.len(), 4);
        assert_eq!(plans.iter().filter(|p| p["state"] == "obsolete").count(), 1);
        assert_eq!(plans.iter().filter(|p| p["state"] == "idle").count(), 1);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM audit_records WHERE action='work_profile.update'"
            )
            .fetch_one(db.pool())
            .await
            .unwrap(),
            1
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn founding_is_owner_only_atomic_and_gates_opening() {
    use uuid::Uuid;
    async fn check(db: &Database) {
        let store = Arc::new(db.clone());
        let app = management(store.clone()).merge(ai_company_api::owner_tasks(store));
        let owner = Client {
            app: app.clone(),
            token: db.init_owner("owner").await.unwrap(),
        };
        let org = owner
            .post(
                "company",
                "company",
                json!({"name":"Firm","root_name":"HQ"}),
            )
            .await;
        let root = &org["root_department"]["id"];
        let dept = owner
            .post(
                "departments",
                "dept",
                json!({"name":"Dept","parent_id":root}),
            )
            .await;
        let a = owner.post("positions", "a", json!({"title":"chief"})).await;
        let b = owner.post("positions", "b", json!({"title":"head"})).await;
        let path = "/owner/v1/leadership";
        let id = Uuid::new_v4();
        let seats = json!({"seats":[
            {"id":id,"dept":root,"position":a["id"],"name":"CEO"},
            {"id":Uuid::new_v4(),"dept":dept["id"],"position":b["id"],"name":"Head"}]});
        let stranger = Client {
            app,
            token: "".to_string(),
        };
        stranger
            .request("POST", path, "", None, seats.clone(), 401)
            .await;
        let mut bad = seats.clone();
        bad["seats"][1]["position"] = json!(Uuid::new_v4());
        owner.request("POST", path, "", None, bad, 409).await;
        assert_eq!(owner.get("/v1/hiring-requests").await, json!([]));
        owner.post(path, "", seats.clone()).await;
        owner.post(path, "", seats.clone()).await;
        let pending = owner.get("/v1/hiring-requests").await;
        assert_eq!(pending.as_array().unwrap().len(), 2);
        assert!(pending[0]["requester_employment_id"].is_null());
        assert!(pending[0]["owner_id"].is_string());
        let audit: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM audit_records WHERE action='leadership.requested'",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(audit, 2);
        owner
            .request(
                "POST",
                &format!("/v1/hiring-requests/{id}/fulfill"),
                "no",
                Some(1),
                json!({}),
                409,
            )
            .await;
        let candidate =
            json!({"name":"CEO","assignment":{"department_id":root,"position_id":a["id"]}});
        // A reserved role stays unavailable until the handbook has been saved.
        assert!(!sqlx::query_scalar::<_, bool>(
            "SELECT ready FROM onboarding_status WHERE request_id=$1"
        )
        .bind(id)
        .fetch_one(db.pool())
        .await
        .unwrap());
        sqlx::query("UPDATE role_training SET completed_at=now(),handbook=$2 WHERE request_id=$1")
            .bind(id)
            .bind(json!({"standards":[{},{},{}]}))
            .execute(db.pool())
            .await
            .unwrap();
        let hired = owner.post("agents", "hire", candidate).await;
        let emp: Uuid = serde_json::from_value(hired["current"]["id"].clone()).unwrap();
        // The director cannot launch a project before the other seats are filled.
        let failed = sqlx::query(
            "INSERT INTO runtime_jobs(employment_id,purpose,meeting_turn,prompt)
            VALUES($1,'meeting',true,'{\"opening\":\"test\"}')",
        )
        .bind(emp)
        .execute(db.pool())
        .await
        .unwrap_err();
        assert_eq!(
            failed.as_database_error().unwrap().code().as_deref(),
            Some("23514")
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn knowledge_session_restricts_the_employee_work_api_until_return() {
    use ai_company_application::employee::EmployeeCredentialStore;
    async fn check(db: &Database) {
        let (org, _, boss) = super::employees::setup(db).await;
        let owner = org.company().await.unwrap().owner_id;
        let (_, job) = super::inspection::personal_agenda(db, boss).await;
        let me = Client {
            app: ai_company_api::employee_tools(Arc::new(db.clone())),
            token: db.issue_employee_token(owner, boss, 3600).await.unwrap(),
        };
        let work = "/employee/v1/work";
        let reply = format!("{work}/{}", job.id);
        let before = me.get(work).await;
        assert!(before["actions"]
            .as_array()
            .unwrap()
            .contains(&json!("open_knowledge")));
        let open =
            json!({"step":job.steps,"decision":{"action":"open_knowledge","question":"夜景"}});
        me.post(&reply, "", open.clone()).await;
        me.request("POST", &reply, "", None, open, 409).await;
        let reading = me.get(work).await;
        assert_eq!(reading["purpose"], "knowledge");
        assert_eq!(reading["actions"], json!(["knowledge", "finish_knowledge"]));
        assert_eq!(reading["assignment"], json!({"question":"夜景"}));
        assert_eq!(reading["coordination"], json!({"knowledge":{}}));
        let denied = json!({"step":reading["step"],"decision":{"action":"done","progress":"完成"}});
        me.request("POST", &reply, "", None, denied, 422).await;
        me.post(&reply, "", json!({"step":reading["step"],"decision":{"action":"finish_knowledge","takeaway":"核对台阶"}})).await;
        let after = me.get(work).await;
        assert_eq!(after["purpose"], "agenda");
        for field in ["plan_id", "title", "source"] {
            assert_eq!(after["assignment"][field], before["assignment"][field]);
        }
        assert_eq!(after["coordination"]["knowledge_takeaway"], "核对台阶");
        me.post(
            &reply,
            "",
            json!({"step":after["step"],"decision":{"action":"done","progress":"已办"}}),
        )
        .await;
    }
    with_db(check).await;
}

#[tokio::test]
async fn study_in_a_personal_plan_keeps_notes_private_and_resumes() {
    use ai_company_application::employee::EmployeeCredentialStore;
    async fn check(db: &Database) {
        let (org, _, boss) = super::employees::setup(db).await;
        let owner = org.company().await.unwrap().owner_id;
        let (_, job) = super::inspection::personal_agenda(db, boss).await;
        let me = Client {
            app: ai_company_api::employee_tools(Arc::new(db.clone())),
            token: db.issue_employee_token(owner, boss, 3600).await.unwrap(),
        };
        let work = "/employee/v1/work";
        let reply = format!("{work}/{}", job.id);
        let send = async |step: i64, decision: Value| {
            me.post(&reply, "", json!({"step":step,"decision":decision}))
                .await;
            me.get(work).await
        };
        let interrupted = db.start_attempt(&job).await.unwrap();
        let call = uuid::Uuid::new_v4();
        interrupted
            .tool_started(call, "secret argument", chrono::Utc::now())
            .await
            .unwrap();
        db.interrupt_unfinished_work().await.unwrap();
        let metadata:(String,String,String)=sqlx::query_as("SELECT a.outcome,c.tool,c.outcome FROM work_attempts a JOIN work_tool_calls c ON c.attempt_id=a.id WHERE c.id=$1")
            .bind(call).fetch_one(db.pool()).await.unwrap();
        assert_eq!(
            metadata,
            ("interrupted".into(), "other".into(), "interrupted".into())
        );
        let first = send(job.steps, json!({"action":"open_study","question":"夜景"})).await;
        assert_eq!(first["purpose"], "study");
        assert_eq!(first["assignment"], json!({"question":"夜景"}));
        assert_eq!(
            first["actions"],
            json!(["knowledge", "study", "finish_study"])
        );
        let id = &first["coordination"]["study"]["id"];
        me.request(
            "POST",
            &reply,
            "",
            None,
            json!({"step":job.steps+1,"decision":{"action":"finish_knowledge"}}),
            422,
        )
        .await;
        let second = send(
            job.steps + 1,
            json!({"action":"study","request":{"op":"discover","title":"路灯"}}),
        )
        .await;
        let goal = &second["coordination"]["knowledge"]["record"];
        let third = send(
            job.steps+2,
            json!({"action":"study","parent":goal,"memo":"私人草稿","request":{"op":"discover","title":"照明范围"}})
        ).await;
        assert_eq!(third["coordination"]["knowledge"]["parent"], *goal);
        let denied = send(
            job.steps + 3,
            json!({"action":"study","request":{"op":"search","query":"test"}}),
        )
        .await;
        assert!(denied["coordination"]["knowledge"]["result"]["error"].is_string());
        let back = send(job.steps + 4, json!({"action":"finish_study"})).await;
        assert_eq!(back["purpose"], "agenda");
        assert!(!back.to_string().contains("私人草稿"));
        let studies = me
            .post("/employee/v1/knowledge", "", json!({"op":"list_studies"}))
            .await;
        assert_eq!(studies["items"][0]["id"], *id);
        let reopened = send(job.steps + 5, json!({"action":"open_study","resume":id})).await;
        assert_eq!(reopened["coordination"]["knowledge"]["memo"], "私人草稿");
        assert_eq!(reopened["coordination"]["study"]["remaining"], 29);
        let catalog = send(
            job.steps + 6,
            json!({"action":"study","request":{"op":"catalog"}}),
        )
        .await;
        assert!(catalog["coordination"]["knowledge"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["parent"] == *goal));
        let inspected = send(
            job.steps + 7,
            json!({"action":"study","request":{"op":"inspect","record":goal}}),
        )
        .await;
        assert_eq!(inspected["coordination"]["knowledge"]["title"], "路灯");
        let finished = send(
            job.steps + 8,
            json!({"action":"finish_study","takeaway":"核对照明"}),
        )
        .await;
        assert_eq!(finished["coordination"]["knowledge_takeaway"], "核对照明");
        let trace:Value=sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(a) ORDER BY step) FROM work_attempts a WHERE job_id=$1 AND scope='study'").bind(job.id).fetch_one(db.pool()).await.unwrap();
        assert_eq!(trace.as_array().unwrap().len(), 7);
        assert!(!trace.to_string().contains("私人草稿"));
        let search: String = sqlx::query_scalar(
            "SELECT c.outcome FROM work_tool_calls c
            JOIN work_attempts a ON a.id=c.attempt_id WHERE a.job_id=$1 AND c.tool='search'",
        )
        .bind(job.id)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(search, "denied");
    }
    with_db(check).await;
}

#[tokio::test]
async fn knowledge_nodes_keep_their_links_and_history_across_rehire() {
    use super::employees::{profile, setup};
    use ai_company_application::{employee::EmployeeCredentialStore, organization::Assignment};
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (agent, first) = org.hire(profile("员工"), job).await.unwrap();
        let id = first.snapshot().id;
        let owner = org.company().await.unwrap().owner_id;
        let client = async |employee| Client {
            app: ai_company_api::employee_tools(Arc::new(db.clone())),
            token: db
                .issue_employee_token(owner, employee, 3600)
                .await
                .unwrap(),
        };
        let me = client(id).await;
        let other = client(boss).await;
        let path = "/employee/v1/knowledge";
        let post = async |data| me.post(path, "", data).await;
        let create = json!({"op":"save_knowledge","title":"反射","content":"尚待验证"});
        let node = post(create.clone()).await;
        let key = &node["id"];
        let read = json!({"op":"read_knowledge","id":key});
        assert_eq!(post(read.clone()).await["links"]["items"], json!([]));
        other
            .request("POST", path, "", None, read.clone(), 422)
            .await;
        let mut forged = create;
        forged["agent_id"] = json!(agent.id.into_uuid());
        me.request("POST", path, "", None, forged, 422).await;

        let a = post(json!({"op":"create_topic","title":"照明"})).await;
        let b = post(json!({"op":"create_topic","title":"材质"})).await;
        let link = |source: &Value, target: &Value| json!({"op":"link_knowledge","source":source["id"],"target":target["id"],"relation":"contains"});
        post(link(&a, &b)).await;
        post(link(&a, &node)).await;
        post(link(&b, &node)).await;
        let root = post(json!({"op":"create_topic","title":"场景"})).await;
        post(link(&root, &a)).await;
        post(link(&b, &root)).await;
        let expand = json!({"op":"expand_topic","id":root["id"]});
        let direct = post(expand.clone()).await;
        assert_eq!(direct["items"].as_array().unwrap().len(), 1);
        assert_eq!(direct["items"][0]["id"], a["id"]);
        let branch = json!({"op":"expand_topic","id":root["id"],"recursive":true});
        let all = post(branch.clone()).await;
        assert_eq!(all["items"].as_array().unwrap().len(), 3);
        assert!(!all.to_string().contains(root["id"].as_str().unwrap()));
        assert_eq!(
            other.post(path, "", branch.clone()).await["items"],
            json!([])
        );
        let outsider = other
            .post(path, "", json!({"op":"create_topic","title":"外部"}))
            .await;
        me.request("POST", path, "", None, link(&a, &outsider), 422)
            .await;
        let edit = json!({"op":"revise_knowledge","id":key,"expected":1,"title":"湿地反光","content":"观察台阶"});
        let mut invalid = edit.clone();
        invalid["evidence"] = json!([uuid::Uuid::new_v4()]);
        me.request("POST", path, "", None, invalid, 422).await;
        assert_eq!(post(edit.clone()).await["version"], 2);
        me.request("POST", path, "", None, edit, 409).await;
        let current = post(read.clone()).await;
        assert_eq!(current["links"]["items"].as_array().unwrap().len(), 2);
        let found =
            post(json!({"op":"expand_topic","id":root["id"],"recursive":true,"query":"台阶"}))
                .await;
        assert_eq!(found["items"].as_array().unwrap().len(), 1);
        assert_eq!(found["items"][0]["version"], 2);
        let links =
            json!({"op":"list_links","id":key,"direction":"incoming","relation":"contains"});
        assert_eq!(
            post(links.clone()).await["items"].as_array().unwrap().len(),
            2
        );
        assert_eq!(other.post(path, "", links).await["items"], json!([]));
        assert_eq!(
            post(json!({"op":"list_links","id":key,"direction":"outgoing"})).await["items"],
            json!([])
        );
        assert_eq!(
            post(json!({"op":"list_links","id":key,"relation":"supports"})).await["items"],
            json!([])
        );
        assert_eq!(
            post(json!({"op":"read_knowledge","id":b["id"]})).await["links"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["target"] == *key)
                .unwrap()["title"],
            "湿地反光"
        );
        let mut unlink = link(&a, &node);
        unlink["op"] = json!("unlink_knowledge");
        post(unlink).await;
        assert_eq!(
            post(read.clone()).await["links"]["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        org.end_employment(id, 1).await.unwrap();
        let back = client(org.rehire(agent.id, job).await.unwrap().snapshot().id).await;
        me.request("POST", path, "", None, read, 401).await;
        let search = json!({"op":"search","query":"台阶"});
        assert_eq!(
            back.post(path, "", search.clone()).await["items"][0]["id"],
            *key
        );
        back.post(
            path,
            "",
            json!({"op":"archive_knowledge","id":key,"expected":2}),
        )
        .await;
        assert_eq!(back.post(path, "", search).await["items"], json!([]));
        assert_eq!(
            back.post(path, "", branch).await["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let versions = back
            .post(path, "", json!({"op":"knowledge_history","id":key}))
            .await;
        assert_eq!(versions["items"][0]["status"], "archived");
        assert_eq!(versions["items"][1]["status"], "superseded");
        let old = back
            .post(
                path,
                "",
                json!({"op":"knowledge_history","query":"尚待验证"}),
            )
            .await;
        assert_eq!(old["items"][0]["id"], *key);
        assert_eq!(old["items"][0]["version"], 1);
        assert_eq!(
            back.post(
                path,
                "",
                json!({"op":"read_knowledge","id":key,"version":1})
            )
            .await["content"],
            "尚待验证"
        );
    }
    with_db(check).await;
}
