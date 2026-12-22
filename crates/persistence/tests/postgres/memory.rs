use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::{
    memory::{Draft, MemoryError, MemoryService},
    organization::Assignment,
};
use ai_company_domain::{
    identity::MemoryId,
    memory::{Layer::*, Retire},
};
use ai_company_persistence::Database;

#[tokio::test]
async fn private_index_ranks_live_sources_and_survives_rehire() {
    use super::inspection::personal_agenda;
    use ai_company_application::{
        knowledge::KnowledgeStore,
        runtime::{Outcome, RuntimeStore, Step},
    };
    use serde_json::{json, Value};

    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let role = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (person, first) = org.hire(profile("灯光"), role).await.unwrap();
        let emp = first.snapshot().id;
        let knowledge = async |cmd: Value| {
            db.knowledge(emp, &serde_json::from_value(cmd).unwrap())
                .await
                .unwrap()
        };
        let save = |title| json!({"op":"save_knowledge","title":title,"content":"仅供本人核对"});
        let old = knowledge(save("很久以前")).await;
        let hot = knowledge(save("常用经验")).await;
        sqlx::query(
            "UPDATE memory_entries SET created_at=now()-interval '100 days' WHERE agent_id=$1",
        )
        .bind(person.id.into_uuid())
        .execute(db.pool())
        .await
        .unwrap();
        knowledge(json!({"op":"read_knowledge","id":hot["id"]})).await;
        knowledge(save("新经验")).await;
        let (_, job) = personal_agenda(db, emp).await;
        let index = &job.coordination.as_ref().unwrap()["memory_index"];
        assert_eq!(index.as_array().unwrap().len(), 2);
        assert_eq!(index[0]["sources"][0]["id"], hot["id"]);
        assert!(!index.to_string().contains("仅供本人核对"));
        db.checkpoint(
            &job,
            &Step {
                outcome: Outcome::Done,
                progress: "整理完成".into(),
                input_tokens: 0,
                output_tokens: 0,
            },
        )
        .await
        .unwrap();
        let (a, b) = tokio::join!(
            db.claim_memory_index(&job, 60.),
            db.claim_memory_index(&job, 60.)
        );
        let mut claimed: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
        assert_eq!(claimed.len(), 1);
        db.finish_memory_index(
            &job,
            claimed.pop().unwrap(),
            Some(r#"{"entries":[{"summary":"合并的经验","sources":[1,2]}]}"#),
            2,
            1,
        )
        .await
        .unwrap();
        assert!(db.claim_memory_index(&job, 60.).await.unwrap().is_none());
        let (_, other) = personal_agenda(db, boss).await;
        assert!(other.coordination.unwrap().get("memory_index").is_none());
        org.end_employment(emp, 1).await.unwrap();
        let back = org.rehire(person.id, role).await.unwrap().snapshot().id;
        let (_, resumed) = personal_agenda(db, back).await;
        assert_eq!(
            resumed.coordination.unwrap()["memory_index"][0]["summary"],
            "合并的经验"
        );
        let change = json!({"op":"archive_knowledge","id":hot["id"],"expected":1});
        db.knowledge(back, &serde_json::from_value(change).unwrap())
            .await
            .unwrap();
        let refreshed = db.next_job(person.id).await.unwrap().unwrap();
        assert!(refreshed
            .coordination
            .unwrap()
            .get("memory_index")
            .is_none());
        let read = json!({"op":"read_knowledge","id":old["id"]});
        assert_eq!(
            db.knowledge(back, &serde_json::from_value(read).unwrap())
                .await
                .unwrap()["title"],
            "很久以前"
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn knowledge_work_history_pins_feedback_across_revisions_and_rehire() {
    use ai_company_application::{
        delivery::Verification,
        knowledge::KnowledgeStore,
        task::{Proposal, TaskService},
    };
    use ai_company_domain::task::{Action::*, Participant::*};
    use serde_json::{json, Value};

    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (agent, first) = org.hire(profile("美术师"), job).await.unwrap();
        let id = first.snapshot().id;
        let owner = org.company().await.unwrap().owner_id;
        let lead = TaskService::new(db, Human(owner));
        let art = TaskService::new(db, Employee(id));
        let task = lead
            .propose(Proposal {
                parent: None,
                candidate: id,
                objective: "地铁站灯箱".into(),
                criteria: "道路可辨认".into(),
                dependencies: vec![],
            })
            .await
            .unwrap()
            .id;
        art.change(task, 1, Accept).await.unwrap();
        art.submit_checked(
            task,
            2,
            "雨夜初版".into(),
            Default::default(),
            Some(Verification {
                method: "近景截图".into(),
                outcome: "passed".into(),
                evidence: "字迹清晰".into(),
            }),
        )
        .await
        .unwrap();
        art.change(task, 3, Discuss("请看远景".into()))
            .await
            .unwrap();
        lead.change(task, 4, Return("反光遮挡台阶".into()))
            .await
            .unwrap();
        art.change(task, 5, Submit("修改反射".into()))
            .await
            .unwrap();
        lead.change(task, 6, Approve(None)).await.unwrap();

        let run = async |employee, cmd: Value| {
            db.knowledge(employee, &serde_json::from_value(cmd).unwrap())
                .await
        };
        let me = async |cmd| run(id, cmd).await.unwrap();
        let hits = me(json!({"op":"search","query":"台阶"})).await;
        assert_eq!(hits["items"], json!([]));
        let returned = &hits["work"]["items"][0];
        assert_eq!(returned["kind"], "return");
        let indexed = db
            .clone()
            .with_embeddings(Some(std::sync::Arc::new(super::semantic::Model::default())));
        let related = indexed
            .knowledge(
                id,
                &serde_json::from_value(json!({"op":"semantic_search","query":"路灯"})).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(related["items"][0]["source"], "work");
        assert_eq!(related["items"][0]["record"], returned["record"]);
        assert_eq!(returned["submission_version"], 3);
        assert_eq!(returned["task_version"], 5);
        assert_eq!(returned["human"], json!(owner.into_uuid()));
        let history = json!({"op":"work_history","task_id":task.into_uuid()});
        let records = me(history.clone()).await;
        let items = records["items"].as_array().unwrap();
        assert_eq!(items.len(), 5);
        let approved = items.iter().find(|r| r["kind"] == "approve").unwrap();
        assert_eq!(approved["submission_version"], 6);
        assert!(approved["excerpt"].is_null());
        let check = &items.iter().find(|r| r["kind"] == "verification").unwrap()["record"];
        let read = |record: &Value| json!({"op":"read_evidence","record":record});
        assert_eq!(
            me(read(check)).await["metadata"]["report"]["evidence"],
            "字迹清晰"
        );
        let original = read(&returned["record"]);
        let candidates: Vec<Value> = sqlx::query_scalar("SELECT memory_index_candidates($1,true)")
            .bind(agent.id.into_uuid())
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(candidates.len(), 3);
        assert!(candidates
            .iter()
            .any(|c| c["record"] == *check && c["excerpt"].as_str().unwrap().contains("字迹清晰")));
        assert!(candidates
            .iter()
            .any(|c| c["record"] == returned["record"] && c["excerpt"] == "反光遮挡台阶"));
        assert_eq!(
            me(original.clone()).await["metadata"]["delivery"],
            "雨夜初版"
        );
        assert_eq!(
            run(boss, history.clone()).await.unwrap()["items"],
            json!([])
        );
        assert!(run(boss, original.clone()).await.is_err());
        let save = json!({"op":"save_knowledge","title":"雨夜","content":"核对通行边界",
            "evidence":[returned["record"],check]});
        assert!(run(boss, save.clone()).await.is_err());
        let key = me(save).await["id"].clone();
        let attach =
            json!({"op":"attach_evidence","id":key,"expected":1,"record":approved["record"]});
        assert_eq!(me(attach).await["version"], 2);
        let current = me(json!({"op":"read_knowledge","id":key})).await;
        assert_eq!(current["evidence"].as_array().unwrap().len(), 3);
        let old = me(json!({"op":"read_knowledge","id":key,"version":1})).await;
        assert_eq!(old["evidence"].as_array().unwrap().len(), 2);
        assert!(!old
            .to_string()
            .contains(approved["record"].as_str().unwrap()));
        org.end_employment(id, 1).await.unwrap();
        assert!(run(id, history.clone()).await.is_err());
        let back = org.rehire(agent.id, job).await.unwrap().snapshot().id;
        assert_eq!(run(back, history).await.unwrap(), records);
        assert_eq!(
            run(back, original).await.unwrap()["metadata"]["feedback"],
            "反光遮挡台阶"
        );
    }
    with_db(check).await;
}

#[tokio::test]
async fn private_memory_lifecycle() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (agent, first) = org.hire(profile("员工"), job).await.unwrap();
        let id = first.snapshot().id;
        let me = MemoryService::new(db, id);
        let other = MemoryService::new(db, boss);
        let experience = me
            .save(Draft {
                layer: Experience,
                key: "meeting-1",
                content: "确定地图分块",
                sources: &[],
                expected: 0,
            })
            .await
            .unwrap();
        let atom = me
            .save(Draft {
                layer: Atom,
                key: "size",
                content: "地图 256",
                sources: &[experience.id],
                expected: 0,
            })
            .await
            .unwrap();
        let scene = me
            .save(Draft {
                layer: Scene,
                key: "地图",
                content: "加载优化",
                sources: &[atom.id],
                expected: 0,
            })
            .await
            .unwrap();
        me.save(Draft {
            layer: Profile,
            key: "profile",
            content: "性能优化经验",
            sources: &[scene.id],
            expected: 0,
        })
        .await
        .unwrap();
        assert_eq!(
            me.current(Profile, "profile")
                .await
                .unwrap()
                .unwrap()
                .sources,
            vec![scene.id]
        );
        assert_eq!(
            me.revision(scene.id).await.unwrap().unwrap().sources,
            vec![atom.id]
        );
        assert!(other.search(Atom, "地图", 5).await.unwrap().is_empty());
        assert!(other.revision(atom.id).await.unwrap().is_none());
        assert!(matches!(
            other.retire(atom.id, Retire::Forget).await,
            Err(MemoryError::Conflict)
        ));
        let foreign = other
            .save(Draft {
                layer: Experience,
                key: "meeting-1",
                content: "另一视角",
                sources: &[],
                expected: 0,
            })
            .await
            .unwrap();
        let update = async |source: MemoryId| {
            me.save(Draft {
                layer: Atom,
                key: "size",
                content: "地图 512",
                sources: &[source],
                expected: 1,
            })
            .await
        };
        assert!(matches!(
            update(foreign.id).await,
            Err(MemoryError::Invalid)
        ));
        assert!(matches!(update(scene.id).await, Err(MemoryError::Invalid)));
        assert_eq!(me.current(Atom, "size").await.unwrap().unwrap().id, atom.id);
        let revised = match tokio::join!(update(experience.id), update(experience.id)) {
            (Ok(m), Err(MemoryError::Conflict)) | (Err(MemoryError::Conflict), Ok(m)) => m,
            r => panic!("{r:?}"),
        };
        assert_eq!(revised.version, 2);
        assert_eq!(me.search(Atom, "地图", 5).await.unwrap().len(), 1);
        assert!(me.search(Atom, "256", 5).await.unwrap().is_empty());
        assert_eq!(
            me.revision(atom.id).await.unwrap().unwrap().content,
            "地图 256"
        );
        me.retire(revised.id, Retire::Archive).await.unwrap();
        assert!(me.current(Atom, "size").await.unwrap().is_none());
        assert!(me.revision(revised.id).await.unwrap().is_some());
        let work = me
            .save(Draft {
                layer: Work,
                key: "task-1",
                content: "准备测试",
                sources: &[],
                expected: 0,
            })
            .await
            .unwrap();
        org.suspend(id, 1).await.unwrap();
        assert!(matches!(
            me.current(Work, "task-1").await,
            Err(MemoryError::Inactive)
        ));
        assert!(matches!(
            me.retire(work.id, Retire::Forget).await,
            Err(MemoryError::Inactive)
        ));
        org.resume(id, 2).await.unwrap();
        org.end_employment(id, 3).await.unwrap();
        let new = org.rehire(agent.id, job).await.unwrap();
        assert!(matches!(
            me.revision(work.id).await,
            Err(MemoryError::Inactive)
        ));
        let back = MemoryService::new(db, new.snapshot().id);
        assert_eq!(
            back.current(Work, "task-1").await.unwrap().unwrap().id,
            work.id
        );
        back.retire(work.id, Retire::Forget).await.unwrap();
        assert!(back.revision(work.id).await.unwrap().is_none());
    }
    with_db(check).await;
}

#[tokio::test]
async fn knowledge_import_preserves_training_evidence_and_employee_edits() {
    use ai_company_application::knowledge::KnowledgeStore;
    use serde_json::{json, Value};
    use std::fs;
    use uuid::Uuid;
    async fn check(db: &Database) {
        let request = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("knowledge-{request}"));
        let dir = root.join(request.to_string());
        let db = db.clone().with_training_root(Some(root.clone()));
        let (org, seat, boss) = setup(&db).await;
        let role = org.create_position("美术", vec![]).await.unwrap();
        let job = Assignment {
            manager_id: Some(boss),
            ..seat
        };
        let (_, staff) = org
            .hire(
                profile("同名"),
                Assignment {
                    position_id: role.id,
                    ..job
                },
            )
            .await
            .unwrap();
        let (_, other) = org.hire(profile("同名"), job).await.unwrap();
        let id = staff.snapshot().id;
        let other = other.snapshot().id;
        sqlx::query("INSERT INTO hiring_requests(id,requester_employment_id,role_title,skills_required,reason,status)
                     VALUES($1,$2,'美术','灯光','业务需要','pending')")
            .bind(request).bind(boss.into_uuid()).execute(db.pool()).await.unwrap();
        sqlx::query(
            "INSERT INTO role_training(request_id,position_id,employment_id,completed_at,handbook)
                     VALUES($1,$2,$3,now(),$4)",
        )
        .bind(request)
        .bind(role.id.into_uuid())
        .bind(id.into_uuid())
        .bind(json!({"standards":[{},{},{}]}))
        .execute(db.pool())
        .await
        .unwrap();
        let search = json!({"op":"search"});
        let run = async |employee, cmd: Value| {
            db.knowledge(employee, &serde_json::from_value(cmd).unwrap())
                .await
        };
        let me = async |cmd: Value| run(id, cmd).await.unwrap();
        let digest = "a".repeat(64);
        let receipt = format!("{}.json", "b".repeat(64));
        let snapshot = format!("{}.json", "c".repeat(64));
        let graph = json!({"schema":1,"request":request,"finished":true,
            "goals":[{"id":1,"title":"夜景","complete":true,"conclusion":"检查道路","sources":[1],"practices":[1]},
                     {"id":2,"title":"反射","complete":false,"conclusion":"","sources":[],"practices":[]}],
            "edges":[{"goal":1,"target":2,"relation":"反光影响通行"}],
            "sources":[{"id":1,"title":"原文","sha256":digest}],
            "practices":[{"id":1,"purpose":"渲染","receipt":receipt,"snapshot":snapshot}],
            "revisions":[{"id":1,"conclusion":"旧结论"}]});
        fs::create_dir_all(dir.join("materials")).unwrap();
        fs::create_dir(dir.join("practice")).unwrap();
        fs::write(dir.join("graph.json"), graph.to_string()).unwrap();
        fs::write(
            dir.join("materials").join(format!("{digest}.json")),
            json!({"text":"原文内容"}).to_string(),
        )
        .unwrap();
        fs::write(dir.join("materials").join(format!("{digest}.bin")), b"ABC").unwrap();
        fs::write(dir.join("practice").join(receipt), r#"{"result":"通过"}"#).unwrap();
        fs::write(dir.join("practice").join(snapshot), r#"{"a":"练习成果"}"#).unwrap();
        db.import_training(None).await;
        assert_eq!(me(search.clone()).await["items"], json!([]));
        sqlx::query("UPDATE hiring_requests SET status='fulfilled',version=version+1 WHERE id=$1")
            .bind(request)
            .execute(db.pool())
            .await
            .unwrap();
        let mut wrong = graph.clone();
        wrong["request"] = json!(Uuid::new_v4());
        fs::write(dir.join("graph.json"), wrong.to_string()).unwrap();
        db.import_training(None).await;
        assert_eq!(me(search.clone()).await["items"], json!([]));
        fs::write(dir.join("graph.json"), graph.to_string()).unwrap();
        tokio::join!(db.import_training(None), db.import_training(Some(request)));
        let found = me(search.clone()).await;
        let items = found["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        let indexed = db
            .clone()
            .with_embeddings(Some(std::sync::Arc::new(super::semantic::Model::default())));
        let related = indexed
            .knowledge(
                id,
                &serde_json::from_value(json!({"op":"semantic_search","query":"路灯"})).unwrap(),
            )
            .await
            .unwrap();
        for kind in ["goal", "material", "practice"] {
            assert!(related["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hit| hit["source"] == "training"
                    && hit["kind"] == kind
                    && hit["record"].is_string()));
        }
        let key = &items.iter().find(|n| n["kind"] == "knowledge").unwrap()["id"];
        let open = &items.iter().find(|n| n["title"] == "反射").unwrap()["id"];
        let unresolved = me(json!({"op":"read_knowledge","id":open})).await;
        assert!(unresolved["content"].as_str().unwrap().contains("尚未解决"));
        assert_eq!(
            unresolved["links"]["items"][0]["description"],
            "反光影响通行"
        );
        assert_eq!(
            run(other, search.clone()).await.unwrap()["items"],
            json!([])
        );
        let read = json!({"op":"read_knowledge","id":key});
        let conclusion = me(read.clone()).await;
        assert_eq!(conclusion["evidence"].as_array().unwrap().len(), 3);
        let hit = me(json!({"op":"search","query":"原文"})).await;
        assert_eq!(hit["items"], json!([]));
        assert_eq!(hit["evidence"]["items"][0]["kind"], "material");
        assert_eq!(
            run(other, json!({"op":"search","query":"原文"}))
                .await
                .unwrap()["evidence"]["items"],
            json!([])
        );
        let records = me(json!({"op":"list_evidence","request":request})).await;
        let record = |kind: &str| {
            records["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["kind"] == kind)
                .unwrap()["record"]
                .clone()
        };
        for (kind, part, expected) in [
            ("practice", "receipt", "通过"),
            ("practice", "snapshot", "练习成果"),
            ("material", "text", "原文内容"),
            ("material", "original", "414243"),
            ("revision", "metadata", "旧结论"),
        ] {
            let cmd = json!({"op":"read_evidence","record":record(kind),"part":part});
            assert!(me(cmd.clone()).await.to_string().contains(expected));
            assert!(run(other, cmd).await.is_err());
        }
        me(json!({"op":"revise_knowledge","id":key,"title":"照明","content":"个人新结论","expected":1})).await;
        me(json!({"op":"attach_evidence","id":key,"record":record("handbook"),"expected":2})).await;
        db.import_training(None).await;
        let current = me(read).await;
        assert_eq!(current["content"], "个人新结论");
        assert_eq!(current["evidence"].as_array().unwrap().len(), 4);
        assert_eq!(
            me(json!({"op":"read_knowledge","id":key,"version":1})).await["evidence"],
            conclusion["evidence"]
        );
        assert_eq!(me(search).await["items"].as_array().unwrap().len(), 3);
        fs::remove_dir_all(root).unwrap();
    }
    with_db(check).await;
}
