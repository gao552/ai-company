use super::{
    employees::{profile, setup},
    with_db, Database,
};
use ai_company_application::{
    action,
    context::{Fragment, Requirement, Source, TaskBrief},
    memory::MemoryService,
    organization::Assignment,
    project::{NewProject, ProjectStore},
    runtime::{Job, Outcome, RuntimeStore, Step},
    task::{Proposal, TaskService, TaskStore},
    work_profile::ProfileStore,
};
use ai_company_domain::{memory::Layer, task::Participant::Human, AgentId, EmploymentId, HumanId};
use serde_json::{json, Value};

async fn finish(db: &Database, job: &Job, result: Value) {
    db.checkpoint(
        job,
        &Step {
            outcome: Outcome::Done,
            progress: result.to_string(),
            input_tokens: 0,
            output_tokens: 0,
        },
    )
    .await
    .unwrap();
}

async fn coordinate(db: &Database, actor: AgentId, job: &Job, mut request: Value) -> Job {
    if !job.is_knowledge() && request["action"] != "open_knowledge" {
        request["progress"] = json!("确认中");
    }
    let (outcome, progress) = action::decision(job, &request.to_string()).unwrap();
    assert_eq!(outcome, Outcome::Coordinate);
    db.checkpoint(
        job,
        &Step {
            outcome,
            progress,
            input_tokens: 0,
            output_tokens: 0,
        },
    )
    .await
    .unwrap();
    let next = db.next_job(actor).await.unwrap().unwrap();
    assert_eq!(next.id, job.id);
    assert_eq!(next.steps, job.steps + 1);
    assert!(!next.progress.contains("Blender"));
    assert!(!next.progress.contains("私有"));
    next
}

async fn project_plan(db: &Database, manager: EmploymentId, members: &[EmploymentId]) -> Job {
    let owner = HumanId::from_uuid(
        sqlx::query_scalar("SELECT owner_id FROM companies")
            .fetch_one(db.pool())
            .await
            .unwrap(),
    );
    let source = Source::initial();
    db.create_project(
        owner,
        NewProject {
            id: source.id,
            name: "建筑".into(),
            lead: manager.into_uuid(),
            members: members.iter().map(|id| id.into_uuid()).collect(),
        },
    )
    .await
    .unwrap();
    db.publish_requirement(
        Human(owner),
        source.clone(),
        Requirement {
            content: "夜景".into(),
            fragments: vec![Fragment {
                key: "scene".into(),
                text: "夜景".into(),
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
                objective: "夜景".into(),
                criteria: "光照".into(),
                dependencies: vec![],
            },
            Some(TaskBrief {
                source: Some(source),
                refs: vec!["scene".into()],
                outputs: vec!["result".into()],
                checks: vec![],
                spec_refs: vec![],
            }),
            true,
        )
        .await
        .unwrap();
    for _ in 0..members.len() + 10 {
        db.advance_deliveries().await.unwrap();
        for agent in db.ready_agents().await.unwrap() {
            let job = db.next_job(agent).await.unwrap().unwrap();
            if job.purpose == "plan" {
                if job.employment == manager {
                    return job;
                }
                continue;
            }
            assert_eq!(job.purpose, "kickoff");
            assert!(!action::available(&job).contains(&"recall_team"));
            finish(db, &job, json!("讨论")).await;
        }
    }
    panic!("未进入正式派工");
}

fn team(job: &Job) -> &Value {
    &job.coordination.as_ref().unwrap()["team"]
}

#[tokio::test]
async fn team_lookup_is_private_paged_and_limited_to_eligible_recipients() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (pm, lead) = org.hire(profile("美术负责人"), job).await.unwrap();
        let lead = lead.snapshot().id;
        let mut staff = Vec::new();
        for n in 0..8 {
            let (_, employee) = org.hire(profile(&format!("美术师{n}")), job).await.unwrap();
            staff.push(employee.snapshot().id);
        }
        let (_, other) = org.hire(profile("组外同事"), job).await.unwrap();
        let other = other.snapshot().id;
        db.update_introduction(other, 0, "Blender 组外专长")
            .await
            .unwrap();
        let plan = project_plan(db, lead, &staff).await;
        let first = &team(&plan)["members"];
        assert_eq!(team(&plan)["total"], 8);
        assert_eq!(first.as_array().unwrap().len(), 6);
        let assignment: Value = serde_json::from_str(&plan.assignment_for_employee()).unwrap();
        assert_eq!(assignment["direct_reports"].as_array().unwrap().len(), 6);
        let coordination = plan.coordination.as_ref().unwrap();
        assert_eq!(coordination["colleagues"].as_array().unwrap().len(), 6);
        assert_eq!(coordination["project"]["member_count"], 9);
        assert!(!coordination.to_string().contains("组外专长"));

        let page = coordinate(db, pm.id, &plan, json!({"action":"recall_team","offset":6})).await;
        let second = team(&page)["members"].as_array().unwrap();
        assert_eq!(second.len(), 2);
        let id = &second[0]["id"];
        assert!(!first.as_array().unwrap().iter().any(|r| r["id"] == *id));
        let chosen = staff.iter().find(|v| json!(v.into_uuid()) == *id).unwrap();
        db.update_introduction(*chosen, 0, "Blender 建模")
            .await
            .unwrap();
        let find = json!({"action":"recall_team","query":"blender"});
        let page = coordinate(db, pm.id, &page, find).await;
        assert_eq!(team(&page)["total"], 1);
        assert_eq!(team(&page)["members"][0]["id"], *id);
        assert_eq!(team(&page)["members"][0]["introduction"], "Blender 建模");
        assert!(!page.assignment_for_employee().contains("Blender"));
        let remember = |employee: Value, expected: i32, note: &str| {
            json!({
                "action":"remember_colleague","employee":employee,"expected":expected,"note":note
            })
        };
        let page = coordinate(
            db,
            pm.id,
            &page,
            remember(json!(other.into_uuid()), 0, "私有组外"),
        )
        .await;
        let mine = MemoryService::new(db, lead);
        assert!(mine
            .search(Layer::Work, "私有", 10)
            .await
            .unwrap()
            .is_empty());
        let saved = coordinate(db, pm.id, &page, remember(id.clone(), 0, "私有印象 夜景")).await;
        // A matching past collaboration surfaces on the default page, even
        // though this person was originally on page two.
        assert_eq!(team(&saved)["members"][0]["id"], *id);
        assert_eq!(team(&saved)["queried"], false);
        let conflict = coordinate(db, pm.id, &saved, remember(id.clone(), 0, "过期判断")).await;
        let revised = coordinate(
            db,
            pm.id,
            &conflict,
            remember(id.clone(), 1, "私有判断 灯光"),
        )
        .await;
        let found = coordinate(
            db,
            pm.id,
            &revised,
            json!({"action":"recall_team","query":"灯光"}),
        )
        .await;
        let result = &team(&found)["members"][0];
        assert_eq!(result["version"], 2);
        assert_eq!(result["note"], "私有判断 灯光");
        assert_eq!(result["introduction"], "Blender 建模");
        assert!(!found.assignment_for_employee().contains("私有"));
        assert_eq!(mine.search(Layer::Work, "私有", 10).await.unwrap().len(), 1);
        for person in [*chosen, boss] {
            assert!(MemoryService::new(db, person)
                .search(Layer::Work, "私有", 10)
                .await
                .unwrap()
                .is_empty());
        }
        let cleared = coordinate(db, pm.id, &found, remember(id.clone(), 2, "")).await;
        assert!(mine
            .search(Layer::Work, "私有", 10)
            .await
            .unwrap()
            .is_empty());
        let last = coordinate(
            db,
            pm.id,
            &cleared,
            json!({"action":"recall_team","query":"组外同事"}),
        )
        .await;
        assert_eq!(team(&last)["total"], 0);
        assert_eq!(
            last.coordination.as_ref().unwrap()["colleagues"][0]["id"],
            json!(other.into_uuid())
        );
        // The selected person is not on the current page. Authorization is
        // checked against live membership, never the filtered search results.
        finish(db, &last, json!({"packages":[{"owner":{"report":id}}]})).await;
        assert_eq!(
            db.status(lead, last.id).await.unwrap().unwrap().state,
            "done"
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn team_notes_stay_private_across_managers_and_do_not_restore_authority() {
    async fn check(db: &Database) {
        use ai_company_domain::memory::Retire;
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (pm, lead) = org.hire(profile("甲"), job).await.unwrap();
        let lead = lead.snapshot().id;
        let (_, second) = org.hire(profile("乙"), job).await.unwrap();
        let (_, staff) = org.hire(profile("张三"), job).await.unwrap();
        let staff = staff.snapshot().id;
        let id = staff.into_uuid();
        db.update_introduction(staff, 0, "Blender 建模")
            .await
            .unwrap();
        let plan = project_plan(db, lead, &[staff]).await;
        let record =
            json!({"action":"remember_colleague","employee":id,"expected":0,"note":"私有观察"});
        let plan = coordinate(db, pm.id, &plan, record.clone()).await;
        let memory = MemoryService::new(db, lead);
        let old = memory
            .search(Layer::Work, "观察", 1)
            .await
            .unwrap()
            .remove(0);
        memory.retire(old.id, Retire::Forget).await.unwrap();
        let plan = coordinate(db, pm.id, &plan, record).await;
        assert!(memory.revision(old.id).await.unwrap().is_none());
        assert_eq!(team(&plan)["members"][0]["version"], 2);

        // Advance past the mandatory calendar gap between the artist's two kickoffs.
        sqlx::query("UPDATE meetings SET starts_at=now()-interval '1 hour',ends_at=now()-interval '10 minutes'
                    WHERE host=$1 AND kind='kickoff'")
            .bind(lead.into_uuid()).execute(db.pool()).await.unwrap();
        let other = project_plan(db, second.snapshot().id, &[staff]).await;
        let person = &team(&other)["members"][0];
        assert_eq!(person["introduction"], "Blender 建模");
        assert_eq!(person["version"], 0);
        assert_eq!(person["note"], "");
        let dept = org
            .create_department(root.department_id, "场景部", "")
            .await
            .unwrap();
        org.reassign(
            staff,
            1,
            Assignment {
                department_id: dept.id,
                ..job
            },
        )
        .await
        .unwrap();
        let current = coordinate(
            db,
            pm.id,
            &plan,
            json!({"action":"recall_team","employee":id}),
        )
        .await;
        assert_eq!(team(&current)["total"], 0);
        assert!(!current
            .coordination
            .as_ref()
            .unwrap()
            .to_string()
            .contains("私有观察"));
        assert_eq!(
            memory.search(Layer::Work, "观察", 1).await.unwrap().len(),
            1
        );
        finish(db, &current, json!({"packages":[{"owner":{"report":id}}]})).await;
        assert_eq!(
            db.status(lead, current.id).await.unwrap().unwrap().state,
            "failed"
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn final_review_can_reuse_the_only_matching_output_across_packages() {
    use ai_company_application::delivery::DeliveryStore;
    use ai_company_domain::task::Participant::Employee;

    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (pm, lead) = org.hire(profile("负责人"), job).await.unwrap();
        let lead = lead.snapshot().id;
        let (analyst, a) = org.hire(profile("分析员"), job).await.unwrap();
        let (artist, b) = org.hire(profile("设计员"), job).await.unwrap();
        let (a, b) = (a.snapshot().id, b.snapshot().id);
        let plan = project_plan(db, lead, &[a, b]).await;
        finish(
            db,
            &plan,
            json!({"packages":[
                {"owner":{"report":a.into_uuid()},"objective":"计算灯数","criteria":"列出依据",
                 "brief":{"outputs":["answer","explanation"]}},
                {"owner":{"report":b.into_uuid()},"objective":"绘制灯光图","criteria":"光照自然",
                 "brief":{"outputs":["result"]}}
            ]}),
        )
        .await;
        let advance = || async {
            db.advance_deliveries().await.unwrap();
            db.advance_deliveries().await.unwrap();
        };
        advance().await;
        let work = db.next_job(analyst.id).await.unwrap().unwrap();
        finish(
            db,
            &work,
            json!({"progress":"计算完成","outputs":{"answer":12,"explanation":"三排各四盏"}}),
        )
        .await;
        advance().await;
        // Both reviews are queued before the manager accepts either delivery.
        let work = db.next_job(artist.id).await.unwrap().unwrap();
        let original = format!("<svg>\n  <!--{}-->\n</svg>\n", "夜景".repeat(4096));
        finish(
            db,
            &work,
            json!({"progress":"绘图完成","outputs":{"result":original}}),
        )
        .await;
        advance().await;
        let first = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(first.purpose, "review");
        assert!(serde_json::from_str::<Value>(&first.prompt).unwrap()["reuse"].is_null());
        finish(db, &first, json!({"action":"approve"})).await;
        advance().await;
        let review = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        let prompt: Value = serde_json::from_str(&review.prompt).unwrap();
        let reuse = &prompt["reuse"];
        assert_eq!(
            reuse["accepted"][0]["outputs"],
            json!({"answer":12,"explanation":"三排各四盏"})
        );
        assert_eq!(reuse["sources"]["result"]["task"], reuse["current"]);
        assert!(!reuse.to_string().contains(&"夜景".repeat(4096)));
        finish(
            db,
            &review,
            json!({"action":"approve","progress":"光照符合要求","reuse":"共十二盏灯，附夜景图"}),
        )
        .await;
        advance().await;
        assert!(db.ready_agents().await.unwrap().is_empty());
        let integrations: i64 =
            sqlx::query_scalar("SELECT count(*) FROM runtime_jobs WHERE purpose='integrate'")
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(integrations, 0);
        let tasks = TaskService::new(db, Employee(lead)).tasks().await.unwrap();
        let parent = tasks.iter().find(|task| task.parent.is_none()).unwrap();
        assert_eq!(parent.delivery.as_deref(), Some("共十二盏灯，附夜景图"));
        let copy = db
            .submission(Employee(lead), parent.id, None)
            .await
            .unwrap();
        assert_eq!(copy["outputs"], json!({"result":original}));
    }
    with_db(check).await;
}

#[tokio::test]
async fn team_review_can_skip_notes_then_recall_the_actual_delivery() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (pm, lead) = org.hire(profile("美术负责人"), job).await.unwrap();
        let lead = lead.snapshot().id;
        let (worker, staff) = org.hire(profile("张三"), job).await.unwrap();
        let staff = staff.snapshot().id;
        let id = staff.into_uuid();
        let plan = project_plan(db, lead, &[staff]).await;
        finish(
            db,
            &plan,
            json!({"packages":[{
                "owner":{"report":id},"objective":"制作路灯","criteria":"光照自然",
                "brief":{"outputs":["result"]}
            }]}),
        )
        .await;
        let advance = || async {
            db.advance_deliveries().await.unwrap();
            db.advance_deliveries().await.unwrap();
        };
        advance().await;
        let work = db.next_job(worker.id).await.unwrap().unwrap();
        assert_eq!(work.purpose, "execute");
        assert!(!action::available(&work).contains(&"remember_colleague"));
        let work = coordinate(
            db,
            worker.id,
            &work,
            json!({
                "action":"update_introduction","expected":0,"introduction":"Blender 建模和布光"
            }),
        )
        .await;
        assert_eq!(
            work.coordination.as_ref().unwrap()["my_profile"]["introduction_version"],
            1
        );
        finish(
            db,
            &work,
            json!({"progress":"完成","outputs":{"result":"夜景"}}),
        )
        .await;
        advance().await;
        let review = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        assert_eq!(
            team(&review)["members"][0]["introduction"],
            "Blender 建模和布光"
        );
        assert!(action::available(&review).contains(&"remember_colleague"));
        finish(
            db,
            &review,
            json!({"action":"approve","progress":"光照符合要求"}),
        )
        .await;
        advance().await;
        let integration = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(integration.purpose, "integrate");
        let person = &team(&integration)["members"][0];
        assert_eq!(person["version"], 0);
        assert!(person.get("records").is_none());
        let details = coordinate(
            db,
            pm.id,
            &integration,
            json!({"action":"recall_team","employee":id}),
        )
        .await;
        let records = &team(&details)["members"][0]["records"];
        assert_eq!(records[0]["action"], "approve");
        assert_eq!(records[0]["author"], json!(lead.into_uuid()));
        assert_eq!(records[0]["submission_version"], records[1]["version"]);
        assert!(records.to_string().contains("光照符合要求"), "{records}");
        // The decision itself owns the comment. Both participants can recover
        // the same decision and the delivered output.
        use ai_company_application::knowledge::KnowledgeStore;
        let note: String = sqlx::query_scalar(
            "SELECT note FROM task_events WHERE task_id=$1 AND action='approve'",
        )
        .bind(serde_json::from_value::<uuid::Uuid>(records[0]["task_id"].clone()).unwrap())
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(note, "光照符合要求");
        let history =
            serde_json::from_value(json!({"op":"work_history","query":"光照符合要求"})).unwrap();
        let decision = db.knowledge(staff, &history).await.unwrap();
        assert_eq!(decision, db.knowledge(lead, &history).await.unwrap());
        let hit = &decision["items"][0];
        assert_eq!(hit["kind"], "approve");
        assert_eq!(hit["author"], records[0]["author"]);
        let snapshot = serde_json::from_value(
            json!({"op":"read_evidence","record":hit["record"],"part":"snapshot"}),
        )
        .unwrap();
        let delivery = db.knowledge(staff, &snapshot).await.unwrap();
        assert!(delivery["text"].as_str().unwrap().contains("夜景"));
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM memory_entries WHERE layer IN ('work','knowledge')",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(count, 0);
    }
    with_db(check).await;
}

#[tokio::test]
async fn knowledge_session_restores_work_with_only_the_chosen_takeaway() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let (pm, lead) = org
            .hire(
                profile("负责人"),
                Assignment {
                    manager_id: Some(boss),
                    ..root
                },
            )
            .await
            .unwrap();
        let plan = project_plan(db, lead.snapshot().id, &[]).await;
        let step = |outcome, text: &str| Step {
            outcome,
            progress: text.into(),
            input_tokens: 17,
            output_tokens: 3,
        };
        let lookup = json!({"action":"recall_team","query":"灯光","progress":"已确定分工"});
        db.checkpoint(&plan, &step(Outcome::Coordinate, &lookup.to_string()))
            .await
            .unwrap();
        let plan = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(team(&plan)["query"], "灯光");
        let open = json!({"action":"open_knowledge","question":"如何检查路灯反光？"});
        let save = json!({"action":"knowledge","memo":"私有草稿","request":{"op":"save_knowledge","title":"夜灯","content":"私有提醒"}});
        assert!(action::decision(&plan, &save.to_string()).is_none());
        let (outcome, raw) = action::decision(&plan, &open.to_string()).unwrap();
        db.checkpoint_session(&plan, &step(outcome, &raw), Some(b"original"))
            .await
            .unwrap();
        let reading = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(reading.id, plan.id);
        assert_eq!(reading.employment, plan.employment);
        assert_eq!(
            action::available(&reading),
            ["knowledge", "finish_knowledge"]
        );
        assert_eq!(
            serde_json::from_str::<Value>(&reading.prompt).unwrap(),
            json!({"question":open["question"]})
        );
        assert_eq!(reading.coordination, Some(json!({"knowledge":{}})));
        assert!(reading.images.is_empty() && reading.progress.is_empty());
        assert!(db.tool_session(&reading).await.unwrap().is_none());
        assert!(action::decision(&reading, &open.to_string()).is_none());
        assert!(db
            .checkpoint(&reading, &step(Outcome::Done, "越界提交"))
            .await
            .is_err());
        assert!(db
            .checkpoint(&plan, &step(Outcome::Continue, "过期"))
            .await
            .is_err());
        let job = coordinate(db, pm.id, &reading, save).await;
        let key = &job.coordination.as_ref().unwrap()["knowledge"]["id"];
        assert!(key.is_string());
        let read = json!({"action":"knowledge","request":{"op":"read_knowledge","id":key}});
        let job = coordinate(db, pm.id, &job, read).await;
        let private = &job.coordination.as_ref().unwrap()["knowledge"];
        assert_eq!(private["memo"], "私有草稿");
        assert_eq!(private["recent"][0]["id"], *key);
        assert!(!private["recent"].to_string().contains("私有提醒"));
        assert_eq!(
            job.coordination.as_ref().unwrap()["knowledge"]["content"],
            "私有提醒"
        );
        db.checkpoint_session(&job, &step(Outcome::Failed, "私有错误"), Some(b"private"))
            .await
            .unwrap();
        let status = db.status(plan.employment, plan.id).await.unwrap().unwrap();
        assert_eq!(status.state, "failed");
        assert_eq!(status.progress, plan.progress);
        assert_eq!((status.input_tokens, status.output_tokens), (51, 9));
        db.resume(plan.employment, plan.id).await.unwrap();
        let resumed = db.next_job(pm.id).await.unwrap().unwrap();
        assert_eq!(resumed.coordination, job.coordination);
        let work = coordinate(
            db,
            pm.id,
            &resumed,
            json!({"action":"finish_knowledge","takeaway":"检查台阶边缘"}),
        )
        .await;
        assert_eq!(work.progress, plan.progress);
        assert_eq!(work.prompt, plan.prompt);
        assert_eq!(team(&work), team(&plan));
        assert_eq!(db.tool_session(&work).await.unwrap().unwrap(), b"original");
        let context = work.coordination.as_ref().unwrap();
        assert_eq!(context["knowledge_takeaway"], "检查台阶边缘");
        assert!(context.get("knowledge").is_none());
        assert!(!context.to_string().contains("私有"));
        let reading = coordinate(db, pm.id, &work, open).await;
        assert_eq!(reading.coordination, Some(json!({"knowledge":{}})));
        let model = std::sync::Arc::new(super::semantic::Model::default());
        let indexed = db.clone().with_embeddings(Some(model.clone()));
        let reading = coordinate(
            &indexed,
            pm.id,
            &reading,
            json!({"action":"knowledge","request":{"op":"semantic_search"}}),
        )
        .await;
        let matches = &reading.coordination.as_ref().unwrap()["knowledge"];
        assert_eq!(matches["items"][0]["id"], *key);
        assert_eq!(model.inputs.lock().unwrap()[0], "夜景\n光照");
        assert!(!matches.to_string().contains("光照"));
        let found = coordinate(
            db,
            pm.id,
            &reading,
            json!({"action":"knowledge","request":{"op":"search","query":"夜灯"}}),
        )
        .await;
        assert_eq!(
            found.coordination.as_ref().unwrap()["knowledge"]["items"][0]["id"],
            *key
        );
        let work = coordinate(db, pm.id, &found, json!({"action":"finish_knowledge"})).await;
        assert_eq!(work.progress, plan.progress);
        assert!(work.coordination.as_ref().unwrap()["knowledge_takeaway"].is_null());
        assert!(action::available(&work).contains(&"recall_team"));
    }
    with_db(check).await;
}
