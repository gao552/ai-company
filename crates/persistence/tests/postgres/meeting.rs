use super::{
    employees::{profile, setup},
    with_db,
};
use ai_company_application::{
    material::{MaterialStore, Upload},
    meeting::{Booking, MeetingError, MeetingStore, Response},
    message::MessageService,
    organization::Assignment,
    runtime::{Outcome, RuntimeStore, Step},
};
use ai_company_domain::task::Participant;
use ai_company_persistence::Database;

async fn sample(db: &Database, who: ai_company_domain::EmploymentId) -> uuid::Uuid {
    let item = db
        .upload(
            Participant::Employee(who),
            Upload {
                name: "资料.txt".into(),
                kind: "text".into(),
                content: "YWJj".into(),
                excerpt: "abc".into(),
                previews: vec![],
            },
        )
        .await
        .unwrap();
    item["id"].as_str().unwrap().parse().unwrap()
}
use chrono::{Duration, Utc};

#[tokio::test]
async fn meeting_reservations() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (_, a) = org.hire(profile("甲"), job).await.unwrap();
        let (_, b) = org.hire(profile("乙"), job).await.unwrap();
        let (a, b) = (a.snapshot().id, b.snapshot().id);
        let start = Utc::now() + Duration::hours(1);
        let booking = |offset: i64| Booking {
            topic: "测试".into(),
            kind: "delivery".into(),
            starts_at: start + Duration::minutes(offset),
            ends_at: start + Duration::minutes(offset + 10),
            invitees: vec![b.into_uuid()],
        };
        let (x, y) = tokio::join!(db.book(boss, booking(0)), db.book(a, booking(0)));
        let (id, host, other) = match (x, y) {
            (Ok(id), Err(MeetingError::Conflict)) => (id, boss, a),
            (Err(MeetingError::Conflict), Ok(id)) => (id, a, boss),
            result => panic!("{result:?}"),
        };
        assert_eq!(
            MessageService::new(db, b).pending(10).await.unwrap().len(),
            1
        );
        for offset in [-14, 14] {
            assert!(matches!(
                db.book(other, booking(offset)).await,
                Err(MeetingError::Conflict)
            ));
        }
        let next = db.book(other, booking(15)).await.unwrap();
        db.respond(b, next, Response::Decline).await.unwrap();
        assert_eq!(db.meetings(b).await.unwrap().as_array().unwrap().len(), 1);
        let doc = sample(db, host).await;
        let guest_doc = sample(db, b).await;
        assert!(db.attach(b, id, &[guest_doc]).await.is_err());
        db.attach(host, id, &[doc]).await.unwrap();
        assert!(db.attach(host, id, &[doc, doc]).await.is_err());
        assert!(db.attach(host, id, &[guest_doc]).await.is_err());
        assert!(db.original(Participant::Employee(b), doc).await.is_err());
        assert!(db.preview(Participant::Employee(b), doc).await.is_err());
        db.respond(b, id, Response::Accept).await.unwrap();
        assert_eq!(
            db.preview(Participant::Employee(b), doc).await.unwrap()["excerpt"],
            "abc"
        );
        assert_eq!(
            db.original(Participant::Employee(b), doc).await.unwrap(),
            b"abc"
        );
        assert!(db
            .original(Participant::Employee(other), doc)
            .await
            .is_err());
        assert!(db
            .materials(Participant::Employee(b))
            .await
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == doc.to_string() && m["can_share"] == false));
        db.advance_deliveries().await.unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
        // Advance this booking into its active window without sleeping.
        sqlx::query("UPDATE meetings SET starts_at=now()-interval '1 minute',ends_at=now()+interval '9 minutes' WHERE id=$1")
            .bind(id).execute(db.pool()).await.unwrap();
        db.advance_deliveries().await.unwrap();
        db.advance_deliveries().await.unwrap();
        let ready = db.ready_agents().await.unwrap();
        assert_eq!(ready.len(), 1);
        let turn = db.next_job(ready[0]).await.unwrap().unwrap();
        assert_eq!(turn.employment, host);
        assert!(db.attach(host, id, &[]).await.is_err());
        assert!(turn.prompt.contains("资料.txt"));
        db.checkpoint(
            &turn,
            &Step {
                outcome: Outcome::Done,
                progress: "主持人发言".into(),
                input_tokens: 1,
                output_tokens: 1,
            },
        )
        .await
        .unwrap();
        let ready = db.ready_agents().await.unwrap();
        assert_eq!(ready.len(), 1);
        let guest = db.next_job(ready[0]).await.unwrap().unwrap();
        assert_eq!(guest.employment, b);
        assert!(guest.prompt.contains("主持人发言"));
        assert!(guest.prompt.contains("资料.txt"));
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM runtime_jobs WHERE meeting_id=$1")
                .bind(id)
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(count, 2);
        db.checkpoint(
            &guest,
            &Step {
                outcome: Outcome::Done,
                progress: "事项确认".into(),
                input_tokens: 1,
                output_tokens: 1,
            },
        )
        .await
        .unwrap();
        let released: bool = sqlx::query_scalar("SELECT ends_at<=now() FROM meetings WHERE id=$1")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert!(released);
        // A tick after early release must not schedule another round.
        db.advance_deliveries().await.unwrap();
        assert!(db.ready_agents().await.unwrap().is_empty());
    }
    with_db(check).await;
}

#[tokio::test]
async fn autonomous_discussion_resumes_work_and_reopens_only_own_delivery() {
    use serde_json::json;
    use sqlx::Executor;
    use uuid::Uuid;
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let (person, worker) = org
            .hire(
                profile("执行人"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let external = org
            .create_department(root.department_id, "咨询", "")
            .await
            .unwrap();
        let (peer, guest) = org
            .hire(
                profile("顾问"),
                Assignment {
                    manager_id: Some(lead),
                    department_id: external.id,
                    ..root
                },
            )
            .await
            .unwrap();
        let boss = ai_company_domain::AgentId::from_uuid(
            sqlx::query_scalar("SELECT agent_id FROM employments WHERE id=$1")
                .bind(lead.into_uuid())
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        let brief = json!({"source":{"id":Uuid::new_v4(),"version":1},"inputs":[{"key":"a","text":"报告"}],"outputs":["text"],"checks":[]});
        sqlx::query("INSERT INTO tasks(id,parent_id,human_reviewer,objective,criteria,assignee,state,version,brief,autonomous)
            VALUES($1,NULL,(SELECT owner_id FROM companies),'整合报告','准确',$2,'working',1,$3,true),
            ($4,$1,NULL,'撰写报告','准确',$5,'working',1,$3,true)")
            .bind(parent).bind(lead.into_uuid()).bind(brief).bind(child).bind(worker.snapshot().id.into_uuid())
            .execute(db.pool()).await.unwrap();
        let tick = || async { db.advance_deliveries().await.unwrap() };
        let step = |outcome, value: serde_json::Value| Step {
            outcome,
            progress: value.to_string(),
            input_tokens: 1,
            output_tokens: 1,
        };
        tick().await;
        let work = db.next_job(person.id).await.unwrap().unwrap();
        let invite = guest.snapshot().id.into_uuid();
        let doc = sample(db, worker.snapshot().id).await;
        let owner = ai_company_domain::HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let help = step(
            Outcome::Coordinate,
            json!({"action":"request_help","request":"需要本机安装确认","progress":"私有记录"}),
        );
        db.checkpoint_session(&work, &help, Some(b"before-help"))
            .await
            .unwrap();
        tick().await;
        assert!(db.next_job(person.id).await.unwrap().is_none());
        assert!(db.resume(work.employment, work.id).await.is_err());
        assert!(db.resume_execution(work.employment, work.id).await.is_err());
        let requests = db.assistance_requests(owner).await.unwrap();
        assert_eq!(requests[0]["request"], "需要本机安装确认");
        assert!(!requests.to_string().contains("私有记录"));
        assert!(db
            .answer_assistance(owner, work.id, work.steps, true)
            .await
            .is_err());
        assert!(db
            .answer_assistance(
                ai_company_domain::HumanId::generate(),
                work.id,
                work.steps + 1,
                true
            )
            .await
            .is_err());
        db.answer_assistance(owner, work.id, work.steps + 1, false)
            .await
            .unwrap();
        let work = db.next_job(person.id).await.unwrap().unwrap();
        assert!(work.progress.contains("未能完成"));
        assert_eq!(
            db.tool_session(&work).await.unwrap().unwrap(),
            b"before-help"
        );
        assert!(work
            .coordination
            .as_ref()
            .unwrap()
            .to_string()
            .contains(&invite.to_string()));
        let meet = step(
            Outcome::Coordinate,
            json!({"action":"meet","topic":"统计口径","materials":[doc],"invitees":[invite,lead.into_uuid()],"progress":"私有草稿"}),
        );
        db.checkpoint_session(&work, &meet, Some(b"saved"))
            .await
            .unwrap();
        assert!(db.checkpoint(&work, &meet).await.is_err());
        for (agent, action, text, prior) in [
            (peer.id, "accept", "可参加", "统计口径"),
            (boss, "accept", "参加", "统计口径"),
            (peer.id, "done", "建议按月", "统计口径"),
            (boss, "done", "同意按月", "建议按月"),
            (person.id, "continue", "跨月如何计算", "建议按月"),
            (peer.id, "done", "按发生日", "跨月如何计算"),
            (boss, "done", "从发生日计算", "按发生日"),
            (person.id, "done", "按发生日归月", "从发生日计算"),
        ] {
            tick().await;
            tick().await;
            assert_eq!(db.ready_agents().await.unwrap(), vec![agent]);
            let turn = db.next_job(agent).await.unwrap().unwrap();
            assert_eq!(turn.purpose, "meeting");
            let speaking = action != "accept";
            assert_eq!(turn.prompt.contains("资料.txt"), speaking);
            assert_eq!(
                db.original(Participant::Employee(turn.employment), doc)
                    .await
                    .is_ok(),
                speaking
            );
            assert!(turn.prompt.contains(prior) && !turn.prompt.contains("私有草稿"));
            db.checkpoint(&turn,&step(Outcome::Done,json!({"action":action,"progress":text,"question":if action=="continue"{text}else{""}}))).await.unwrap();
        }
        // The last response commits the minutes and releases the caller immediately.
        let resumed = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(work.id, resumed.id);
        assert!(!resumed.prompt.contains("资料.txt"));
        assert!(resumed.progress.contains("按发生日归月") && resumed.progress.contains("私有草稿"));
        assert_eq!(db.tool_session(&resumed).await.unwrap().unwrap(), b"saved");
        // A later booking can be declined without resubmitting the work.
        let retry = step(
            Outcome::Coordinate,
            json!({"action":"meet","topic":"补充","invitees":[invite],"progress":"草稿"}),
        );
        db.checkpoint(&resumed, &retry).await.unwrap();
        sqlx::query("UPDATE meetings SET starts_at=now()-interval '1 minute',ends_at=now()+interval '1 minute' WHERE id IN(SELECT id FROM project_dialogues WHERE closed_at IS NULL)").execute(db.pool()).await.unwrap();
        tick().await;
        let invitation = db.next_job(peer.id).await.unwrap().unwrap();
        db.checkpoint(
            &invitation,
            &step(Outcome::Failed, json!({"progress":"暂时断线"})),
        )
        .await
        .unwrap();
        tick().await;
        assert!(db.next_job(person.id).await.unwrap().is_none());
        db.resume(invitation.employment, invitation.id)
            .await
            .unwrap();
        let invitation = db.next_job(peer.id).await.unwrap().unwrap();
        db.checkpoint(
            &invitation,
            &step(
                Outcome::Done,
                json!({"action":"decline","progress":"无补充"}),
            ),
        )
        .await
        .unwrap();
        tick().await;
        let work = db.next_job(person.id).await.unwrap().unwrap();
        assert!(work.progress.contains("未形成决议"));
        // A resolved answer must not require a model call for a redundant summary.
        db.checkpoint(&work, &retry).await.unwrap();
        sqlx::query("UPDATE meetings SET starts_at=now()-interval '1 minute',ends_at=now()+interval '14 minutes'
             WHERE id IN(SELECT id FROM project_dialogues WHERE closed_at IS NULL)").execute(db.pool()).await.unwrap();
        tick().await;
        for (action, text) in [("accept", "有信息"), ("resolved", "问题已解决")] {
            let turn = db.next_job(peer.id).await.unwrap().unwrap();
            db.checkpoint(
                &turn,
                &step(Outcome::Done, json!({"action":action,"progress":text})),
            )
            .await
            .unwrap();
        }
        let work = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(work.purpose, "execute");
        assert!(work.progress.contains("问题已解决"));
        let closed: bool = sqlx::query_scalar(
            "SELECT bool_and(d.closed_at IS NOT NULL AND m.ends_at<=now())
            FROM project_dialogues d JOIN meetings m USING(id)",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert!(closed);
        // End a live meeting while an invitee has an in-flight turn.
        db.checkpoint(&work, &retry).await.unwrap();
        assert!(db.resume_execution(work.employment, work.id).await.is_err());
        let id:Uuid=sqlx::query_scalar("UPDATE meetings SET starts_at=now()-interval '1 minute',ends_at=now()+interval '14 minutes'
             WHERE id IN(SELECT id FROM project_dialogues WHERE closed_at IS NULL) RETURNING id").fetch_one(db.pool()).await.unwrap();
        tick().await;
        let pending = db.next_job(peer.id).await.unwrap().unwrap();
        assert!(matches!(
            db.respond(guest.snapshot().id, id, Response::End).await,
            Err(MeetingError::Forbidden)
        ));
        db.respond(work.employment, id, Response::End)
            .await
            .unwrap();
        let late = step(Outcome::Done, json!({"action":"accept","progress":"参加"}));
        assert!(db.checkpoint(&pending, &late).await.is_err());
        assert!(db.next_job(peer.id).await.unwrap().is_none());
        let work = db.next_job(person.id).await.unwrap().unwrap();
        assert!(work.progress.contains("提前结束"));
        // No new answers means no third round, even if there is time to spare.
        db.checkpoint(&work, &retry).await.unwrap();
        db.pool().execute("UPDATE meetings SET starts_at=now()-interval '1 minute',ends_at=now()+interval '14 minutes'
            WHERE id IN(SELECT id FROM project_dialogues WHERE closed_at IS NULL)").await.unwrap();
        tick().await;
        for (speaker, reply) in [
            (peer.id, json!({"action":"accept","progress":"参加"})),
            (peer.id, json!({"action":"done","progress":"还缺数据"})),
            (
                person.id,
                json!({"action":"continue","progress":"等待数据","question":"最晚什么时候能提供？"}),
            ),
            (peer.id, json!({"action":"done","progress":"还缺数据"})),
        ] {
            let turn = db.next_job(speaker).await.unwrap().unwrap();
            db.checkpoint(&turn, &step(Outcome::Done, reply))
                .await
                .unwrap();
        }
        let work = db.next_job(person.id).await.unwrap().unwrap();
        assert_eq!(work.purpose, "execute");
        assert!(work.progress.contains("均与上轮相同"));
        // An expired reservation releases the original session even after a missed turn.
        db.checkpoint(&work, &retry).await.unwrap();
        db.pool().execute("UPDATE meetings SET starts_at=now()-interval '20 minutes',ends_at=now()-interval '5 minutes'
            WHERE id IN (SELECT id FROM project_dialogues WHERE closed_at IS NULL)").await.unwrap();
        tick().await;
        assert!(db
            .next_job(person.id)
            .await
            .unwrap()
            .unwrap()
            .progress
            .contains("过期"));
        for n in 1..=2 {
            let work = db.next_job(person.id).await.unwrap().unwrap();
            if n == 2 {
                assert!(work.prompt.contains("补充依据"));
            }
            db.checkpoint(
                &work,
                &step(
                    Outcome::Done,
                    json!({"progress":"完成","outputs":{"text":format!("报告{n}")}}),
                ),
            )
            .await
            .unwrap();
            tick().await;
            tick().await;
            let review = db.next_job(boss).await.unwrap().unwrap();
            assert_eq!(review.purpose, "review");
            let notes = &review.coordination.as_ref().unwrap()["decisions"];
            assert_eq!(notes.as_array().unwrap().len(), 1);
            assert_eq!(notes[0]["conclusion"], "按发生日归月");
            assert!(!notes.to_string().contains("私有草稿"));
            db.checkpoint(
                &review,
                &step(Outcome::Done, json!({"action":"approve","progress":"通过"})),
            )
            .await
            .unwrap();
            tick().await;
            tick().await;
            let merge = db.next_job(boss).await.unwrap().unwrap();
            assert_eq!(merge.purpose, "integrate");
            if n == 1 {
                let iterate = |id| {
                    step(
                        Outcome::Coordinate,
                        json!({"action":"iterate","task_id":id,"progress":"补充依据"}),
                    )
                };
                db.checkpoint(&merge, &iterate(parent)).await.unwrap();
                let retry = db.next_job(boss).await.unwrap().unwrap();
                assert!(retry.progress.contains("无法重开"));
                db.checkpoint(&retry, &iterate(child)).await.unwrap();
                tick().await;
            } else {
                assert!(merge.prompt.contains("报告2"));
                assert_eq!(
                    sqlx::query_scalar::<_, i64>(
                        "SELECT count(*) FROM task_submissions WHERE task_id=$1"
                    )
                    .bind(child)
                    .fetch_one(db.pool())
                    .await
                    .unwrap(),
                    2
                );
                // Even a participant must not receive these minutes in an unrelated project.
                sqlx::query("INSERT INTO tasks(id,human_reviewer,objective,criteria,assignee,state,version,brief,autonomous)
                   SELECT gen_random_uuid(),human_reviewer,'另一个项目',criteria,$2,'working',1,brief,true FROM tasks WHERE id=$1")
                    .bind(parent).bind(invite).execute(db.pool()).await.unwrap();
                tick().await;
                let unrelated = db.next_job(peer.id).await.unwrap().unwrap();
                assert_eq!(unrelated.coordination.unwrap()["decisions"], json!([]));
            }
        }
    }
    with_db(check).await;
}

#[tokio::test]
async fn consultation_keeps_drafts_private_and_delegates_only_named_materials() {
    use ai_company_application::agenda::{AgendaStore, Consultation};
    use ai_company_domain::HumanId;
    use serde_json::json;
    use uuid::Uuid;
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let job = Assignment {
            manager_id: Some(lead),
            ..root
        };
        let (a, first) = org.hire(profile("顾问"), job).await.unwrap();
        let (b, second) = org.hire(profile("同事"), job).await.unwrap();
        let (author, guest) = (first.snapshot().id, second.snapshot().id);
        let owner = HumanId::from_uuid(
            sqlx::query_scalar("SELECT owner_id FROM companies")
                .fetch_one(db.pool())
                .await
                .unwrap(),
        );
        let item = db
            .upload(
                Participant::Human(owner),
                Upload {
                    name: "方案.md".into(),
                    kind: "text".into(),
                    content: "YWJj".into(),
                    excerpt: "原始资料".into(),
                    previews: vec![],
                },
            )
            .await
            .unwrap();
        let doc: Uuid = item["id"].as_str().unwrap().parse().unwrap();
        let source = Uuid::new_v4();
        let ask = |share| Consultation {
            source,
            topic: "请先看".into(),
            recipients: vec![author.into_uuid()],
            materials: vec![doc],
            allow_sharing: share,
        };
        let mut bad = ask(true);
        bad.recipients.push(Uuid::new_v4());
        assert!(db.consult(owner, bad).await.is_err());
        assert_eq!(db.consultations(owner, source).await.unwrap(), json!([]));
        let step = |outcome, progress: String| Step {
            outcome,
            progress,
            input_tokens: 1,
            output_tokens: 1,
        };
        let meet = step(
            Outcome::Coordinate,
            json!({"action":"meet","topic":"讨论样品","materials":[doc],
            "invitees":[guest.into_uuid()],"progress":"私人草稿"})
            .to_string(),
        );
        for share in [false, true] {
            db.consult(owner, ask(share)).await.unwrap();
            db.advance_plans().await.unwrap();
            let initial = db.next_job(a.id).await.unwrap().unwrap();
            assert!(initial.prompt.contains("原始资料"));
            assert!(db.next_job(b.id).await.unwrap().is_none());
            db.checkpoint(&initial, &meet).await.unwrap();
            db.advance_deliveries().await.unwrap();
            assert!(!db
                .consultations(owner, source)
                .await
                .unwrap()
                .to_string()
                .contains("私人草稿"));
            assert!(db
                .original(Participant::Employee(guest), doc)
                .await
                .is_err());
            if share {
                for action in ["accept", "resolved"] {
                    db.advance_deliveries().await.unwrap();
                    let turn = db.next_job(b.id).await.unwrap().unwrap();
                    assert_eq!(turn.prompt.contains("原始资料"), action == "resolved");
                    assert!(!turn.prompt.contains("私人草稿"));
                    db.checkpoint(
                        &turn,
                        &step(
                            Outcome::Done,
                            json!({"action":action,"progress":"意见已明确"}).to_string(),
                        ),
                    )
                    .await
                    .unwrap();
                }
            } else {
                assert!(db.next_job(b.id).await.unwrap().is_none());
            }
            let resumed = db.next_job(a.id).await.unwrap().unwrap();
            assert_eq!(initial.id, resumed.id);
            assert_eq!(resumed.progress.contains("意见已明确"), share);
            db.checkpoint(&resumed, &step(Outcome::Done, "最终意见".into()))
                .await
                .unwrap();
        }
        db.consult(owner, ask(false)).await.unwrap();
        db.advance_plans().await.unwrap();
        let pending = db.next_job(a.id).await.unwrap().unwrap();
        db.close_consultations(owner, source).await.unwrap();
        assert!(db.checkpoint(&pending, &meet).await.is_err());
        let rows = db.consultations(owner, source).await.unwrap();
        assert_eq!(rows[0]["response"], "最终意见");
        assert_eq!(rows[1]["response"], "最终意见");
        assert_eq!(rows[2]["state"], "cancelled");
        assert!(rows[2]["response"].is_null());
        assert_eq!(
            db.consultations(owner, Uuid::new_v4()).await.unwrap(),
            json!([])
        );
    }
    with_db(check).await;
}
