use super::{
    employees::{profile, setup},
    with_db, Database,
};
use ai_company_application::{
    action,
    agenda::{AgendaStore, PlanAction},
    context::{BriefRef, Fragment, Requirement, Source, TaskBrief},
    material::{MaterialStore, Upload},
    organization::Assignment,
    project::{Audience, Change, NewProject, ProjectStore, Publication},
    runtime::{Outcome, RuntimeStore, Step},
    task::{Proposal, TaskService, TaskStore},
};
use ai_company_domain::{task::Participant::*, HumanId};
use serde_json::{json, Value};
use uuid::Uuid;

async fn owner(db: &Database) -> HumanId {
    HumanId::from_uuid(
        sqlx::query_scalar("SELECT owner_id FROM companies")
            .fetch_one(db.pool())
            .await
            .unwrap(),
    )
}
async fn upload(db: &Database, by: ai_company_domain::task::Participant, text: &str) -> Uuid {
    let result = db
        .upload(
            by,
            Upload {
                name: "参考.txt".into(),
                kind: "text".into(),
                content: "YWJj".into(),
                excerpt: text.into(),
                previews: vec![],
            },
        )
        .await
        .unwrap();
    result["id"].as_str().unwrap().parse().unwrap()
}
fn publish(material: Uuid) -> Publication {
    Publication {
        title: "规范".into(),
        category: "项目依据".into(),
        material,
        document: None,
        expected: 0,
        readers: None,
    }
}
fn step(outcome: Outcome, progress: &str) -> Step {
    Step {
        outcome,
        progress: progress.into(),
        input_tokens: 0,
        output_tokens: 0,
    }
}

#[tokio::test]
async fn membership_invitations_expiry_archive_and_library_visibility() {
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let owner = owner(db).await;
        let (person, seat) = org
            .hire(
                profile("员工甲"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let staff = seat.snapshot().id;
        let who = Employee(staff);
        let author = Human(owner);
        let create = |members| NewProject {
            id: Uuid::new_v4(),
            name: "协作".into(),
            lead: lead.into_uuid(),
            members,
        };
        let one = db.create_project(owner, create(vec![])).await.unwrap();
        let two = db
            .create_project(owner, create(vec![staff.into_uuid()]))
            .await
            .unwrap();
        let public = upload(db, author, "第一版").await;
        let private = upload(db, author, "仅负责人").await;
        let item = db
            .publish_material(author, one, publish(public))
            .await
            .unwrap();
        let document: Uuid = serde_json::from_value(item["document"].clone()).unwrap();
        db.publish_material(
            author,
            one,
            Publication {
                readers: Some(vec![lead.into_uuid()]),
                ..publish(private)
            },
        )
        .await
        .unwrap();
        assert!(db.original(who, public).await.is_err());
        assert!(db.project(who, one).await.is_err());
        let invite = || Change::Invite {
            employee: staff.into_uuid(),
            reports_to: None,
            support_minutes: None,
        };
        db.change_project(Employee(lead), one, invite())
            .await
            .unwrap();
        assert!(db.original(who, public).await.is_err());
        assert_eq!(db.projects(who).await.unwrap().as_array().unwrap().len(), 2);
        db.advance_plans().await.unwrap();
        let job = db.next_job(person.id).await.unwrap().unwrap();
        assert!(job.prompt.contains("project_invitation"));
        assert!(!job.prompt.contains("第一版"));
        let plan: Uuid = sqlx::query_scalar(
            "SELECT invitation FROM pending_project_invitations WHERE job_id=$1",
        )
        .bind(job.id)
        .fetch_one(db.pool())
        .await
        .unwrap();
        for op in [PlanAction::Cancel, PlanAction::Complete] {
            assert!(db.act_on_plan(staff, plan, op, None).await.is_err());
        }
        assert!(db
            .checkpoint(&job, &step(Outcome::Done, "已完成"))
            .await
            .is_err());
        let (out, body) = action::decision(&job, r#"{"action":"accept_project"}"#).unwrap();
        db.checkpoint(&job, &step(out, &body)).await.unwrap();
        assert!(db.checkpoint(&job, &step(out, &body)).await.is_err());
        assert_eq!(db.original(who, public).await.unwrap(), b"abc");
        assert!(db.preview(who, private).await.is_err());
        assert_eq!(
            db.project(who, one).await.unwrap()["library"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let grant = |expected, employees| Change::Access {
            material: private,
            expected,
            audience: Audience::Named { employees },
        };
        assert!(db
            .change_project(who, one, grant(1, vec![staff.into_uuid()]))
            .await
            .is_err());
        db.change_project(author, one, grant(1, vec![staff.into_uuid()]))
            .await
            .unwrap();
        assert!(db.preview(who, private).await.is_ok());
        assert!(db
            .change_project(author, one, grant(1, vec![]))
            .await
            .is_err());
        db.change_project(author, one, grant(2, vec![lead.into_uuid()]))
            .await
            .unwrap();
        assert!(db.preview(who, private).await.is_err());
        db.acknowledge_material(who, one, public).await.unwrap();
        assert_eq!(
            db.project(who, one).await.unwrap()["library"][0]["unread"],
            false
        );
        let second = upload(db, author, "第二版").await;
        let next = || Publication {
            document: Some(document),
            expected: 1,
            ..publish(second)
        };
        let (a, b) = tokio::join!(
            db.publish_material(author, one, next()),
            db.publish_material(author, one, next())
        );
        assert_ne!(a.is_ok(), b.is_ok());
        let data = db.project(who, one).await.unwrap();
        let list = db.projects(who).await.unwrap();
        let row = list
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["id"] == one.to_string())
            .unwrap();
        assert_eq!(row["updates"].as_array().unwrap().len(), 1);
        assert_eq!(row["updates"][0]["revision"], 2);
        assert_eq!(data["library"][0]["revision"], 2);
        assert_eq!(data["library"][0]["unread"], true);
        assert_eq!(db.preview(who, public).await.unwrap()["excerpt"], "第一版");
        assert!(db
            .publish_material(who, two, publish(public))
            .await
            .is_err());
        let file = upload(db, who, "我的资料").await;
        db.publish_material(who, two, publish(file)).await.unwrap();
        assert_eq!(
            db.preview(author, file).await.unwrap()["excerpt"],
            "我的资料"
        );
        db.change_project(who, one, Change::Leave).await.unwrap();
        assert!(db.original(who, public).await.is_err());
        assert!(db.project(who, two).await.is_ok());
        db.change_project(author, one, invite()).await.unwrap();
        db.change_project(who, one, Change::Decline).await.unwrap();
        assert!(db.project(who, one).await.is_err());
        db.change_project(
            author,
            one,
            Change::Assign {
                employee: staff.into_uuid(),
                reports_to: None,
                support_minutes: Some(15),
            },
        )
        .await
        .unwrap();
        assert!(db.original(who, public).await.is_err());
        let named = upload(db, author, "支援范围").await;
        db.publish_material(
            author,
            one,
            Publication {
                readers: Some(vec![staff.into_uuid()]),
                ..publish(named)
            },
        )
        .await
        .unwrap();
        assert!(db.original(who, named).await.is_ok());
        sqlx::query("UPDATE project_members SET support_until=now()-interval '1 minute' WHERE project_id=$1 AND employee=$2")
            .bind(one).bind(staff.into_uuid()).execute(db.pool()).await.unwrap();
        assert!(db.original(who, named).await.is_err());
        db.change_project(
            author,
            one,
            Change::Invite {
                employee: staff.into_uuid(),
                reports_to: None,
                support_minutes: Some(15),
            },
        )
        .await
        .unwrap();
        db.advance_plans().await.unwrap();
        let pending = db.next_job(person.id).await.unwrap().unwrap();
        sqlx::query("UPDATE project_members SET support_until=now()-interval '1 minute' WHERE project_id=$1 AND employee=$2")
            .bind(one).bind(staff.into_uuid()).execute(db.pool()).await.unwrap();
        assert!(db.next_job(person.id).await.unwrap().is_none());
        assert!(db.checkpoint(&pending, &step(out, &body)).await.is_err());
        assert!(db.change_project(who, one, Change::Accept).await.is_err());
        db.advance_plans().await.unwrap();
        assert!(db.project(who, one).await.is_err());
        db.change_project(author, two, Change::Archive)
            .await
            .unwrap();
        assert!(db.project(who, two).await.is_err());
        assert_eq!(db.project(author, two).await.unwrap()["archived"], true);
    }
    with_db(check).await;
}

#[tokio::test]
async fn project_reporting_controls_kickoff_delegation_and_pinned_inputs() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let owner = owner(db).await;
        let job = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (pm, manager) = org.hire(profile("负责人"), job).await.unwrap();
        let manager = manager.snapshot().id;
        let (_, excluded) = org
            .hire(
                profile("非项目直属员工"),
                Assignment {
                    manager_id: Some(manager),
                    ..root
                },
            )
            .await
            .unwrap();
        let (staff, employee) = org.hire(profile("本部门成员"), job).await.unwrap();
        let employee = employee.snapshot().id;
        let source = Source::initial();
        let project = db
            .create_project(
                owner,
                NewProject {
                    id: source.id,
                    name: "项目".into(),
                    lead: manager.into_uuid(),
                    members: vec![employee.into_uuid()],
                },
            )
            .await
            .unwrap();
        let version = upload(db, Human(owner), "指定的原版本").await;
        let item = db
            .publish_material(Human(owner), project, publish(version))
            .await
            .unwrap();
        db.publish_requirement(
            Human(owner),
            source.clone(),
            Requirement {
                content: "交付报告".into(),
                fragments: vec![Fragment {
                    key: "a".into(),
                    text: "交付报告".into(),
                }],
            },
        )
        .await
        .unwrap();
        let brief = TaskBrief {
            source: Some(source),
            refs: vec!["a".into()],
            outputs: vec!["报告".into()],
            checks: vec![],
            spec_refs: vec![BriefRef {
                kind: "project_material".into(),
                id: version.to_string(),
                sha256: None,
                label: None,
            }],
        };
        let proposal = |candidate| Proposal {
            candidate,
            parent: None,
            objective: "报告".into(),
            criteria: "完整".into(),
            dependencies: vec![],
        };
        let service = TaskService::new(db, Human(owner));
        assert!(service
            .propose_delivery(None, proposal(boss), Some(brief.clone()), true)
            .await
            .is_err());
        let mut invalid = brief.clone();
        invalid.spec_refs[0].id = Uuid::new_v4().to_string();
        assert!(service
            .propose_delivery(None, proposal(manager), Some(invalid), true)
            .await
            .is_err());
        let main = service
            .propose_delivery(None, proposal(manager), Some(brief), true)
            .await
            .unwrap();
        let tick = || async { db.advance_deliveries().await.unwrap() };
        tick().await;
        tick().await;
        let people: Vec<Uuid> =
            sqlx::query_scalar("SELECT participants FROM meetings WHERE task_id=$1")
                .bind(main.id.into_uuid())
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(people, vec![employee.into_uuid(), manager.into_uuid()]);
        assert!(!people.contains(&excluded.snapshot().id.into_uuid()));
        for agent in [staff.id, pm.id] {
            tick().await;
            let j = db.next_job(agent).await.unwrap().unwrap();
            assert_eq!(j.purpose, "kickoff");
            db.checkpoint(&j, &step(Outcome::Done, "已讨论"))
                .await
                .unwrap();
        }
        tick().await;
        let plan = db.next_job(pm.id).await.unwrap().unwrap();
        let data: Value = serde_json::from_str(&plan.prompt).unwrap();
        assert_eq!(data["direct_reports"].as_array().unwrap().len(), 1);
        assert_eq!(
            data["direct_reports"][0]["id"],
            employee.into_uuid().to_string()
        );
        assert_eq!(data["materials"][0]["revision"], 1);
        let assign = json!({"packages":[{"owner":{"report":employee.into_uuid()}}]});
        db.checkpoint(&plan, &step(Outcome::Done, &assign.to_string()))
            .await
            .unwrap();
        tick().await;
        tick().await;
        let newer = upload(db, Human(owner), "新版另行查阅").await;
        db.publish_material(
            Human(owner),
            project,
            Publication {
                document: Some(serde_json::from_value(item["document"].clone()).unwrap()),
                expected: 1,
                ..publish(newer)
            },
        )
        .await
        .unwrap();
        let work = db.next_job(staff.id).await.unwrap().unwrap();
        assert_eq!(work.purpose, "execute");
        let restricted = upload(db, Human(owner), "补充参考").await;
        db.publish_material(
            Human(owner),
            project,
            Publication {
                readers: Some(vec![manager.into_uuid()]),
                ..publish(restricted)
            },
        )
        .await
        .unwrap();
        assert!(db.original(Employee(employee), restricted).await.is_err());
        let request = |kind: &str| {
            json!({"action":"request_access","kind":kind,"request":"需要补充参考","progress":"个人草稿"}).to_string()
        };
        assert!(action::decision(&work, &request("admin")).is_none());
        let (out, raw) = action::decision(&work, &request("material")).unwrap();
        db.checkpoint_session(&work, &step(out, &raw), Some(b"saved"))
            .await
            .unwrap();
        let pending = db.assistance_requests(owner).await.unwrap();
        assert_eq!(pending[0]["access_kind"], "material");
        assert!(!pending.to_string().contains("个人草稿"));
        assert!(db
            .answer_assistance(owner, work.id, work.steps + 1, true)
            .await
            .is_err());
        let decide_access = |step, approve, material: Option<Uuid>| {
            serde_json::from_value(json!({
            "action":"decide_access","job":work.id,"step":step,"approve":approve,
            "material":material,"note":"已核对申请范围"}))
            .unwrap()
        };
        for (by, n, id) in [
            (Employee(manager), work.steps + 1, restricted),
            (Human(owner), work.steps, restricted),
            (Human(owner), work.steps + 1, Uuid::new_v4()),
        ] {
            assert!(db
                .iteration(by, project, decide_access(n, true, Some(id)))
                .await
                .is_err());
        }
        assert!(db.original(Employee(employee), restricted).await.is_err());
        db.iteration(
            Human(owner),
            project,
            decide_access(work.steps + 1, true, Some(restricted)),
        )
        .await
        .unwrap();
        assert!(db
            .iteration(
                Human(owner),
                project,
                decide_access(work.steps + 1, true, Some(restricted))
            )
            .await
            .is_err());
        assert!(db.original(Employee(employee), restricted).await.is_ok());
        assert!(db.original(Employee(manager), restricted).await.is_ok());
        let resumed_access = db.next_job(staff.id).await.unwrap().unwrap();
        assert_eq!(resumed_access.id, work.id);
        assert_eq!(
            db.tool_session(&resumed_access).await.unwrap().unwrap(),
            b"saved"
        );
        assert!(resumed_access.progress.contains("已获准阅读"));
        let (out, raw) = action::decision(&resumed_access, &request("environment")).unwrap();
        db.checkpoint(&resumed_access, &step(out, &raw))
            .await
            .unwrap();
        db.iteration(
            Human(owner),
            project,
            decide_access(resumed_access.steps + 1, false, None),
        )
        .await
        .unwrap();
        let work = db.next_job(staff.id).await.unwrap().unwrap();
        assert!(work.progress.contains("驳回"));
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM audit_records WHERE action IN ('access.request','project.access_decision')
                    AND NOT after::text LIKE '%个人草稿%'").fetch_one(db.pool()).await.unwrap(),4);
        assert!(db
            .change_project(
                Human(owner),
                project,
                Change::Access {
                    material: version,
                    expected: 1,
                    audience: Audience::Named {
                        employees: vec![manager.into_uuid()]
                    }
                }
            )
            .await
            .is_err());
        assert!(work.prompt.contains("指定的原版本") && !work.prompt.contains("新版另行查阅"));
        assert_eq!(
            db.project_inputs(&work).await.unwrap(),
            vec![("参考.txt".into(), b"abc".to_vec())]
        );
        assert!(db
            .change_project(Employee(employee), project, Change::Leave)
            .await
            .is_err());
        let read =
            json!({"action":"read_material","progress":"查阅", "material":newer}).to_string();
        let (out, raw) = action::decision(&work, &read).unwrap();
        db.checkpoint(&work, &step(out, &raw)).await.unwrap();
        let resumed = db.next_job(staff.id).await.unwrap().unwrap();
        assert!(resumed.prompt.contains("指定的原版本") && resumed.prompt.contains("新版另行查阅"));
        assert!(db.project_inputs(&work).await.unwrap().is_empty());
        assert_eq!(db.project_inputs(&resumed).await.unwrap().len(), 2);
        let company_manager: Uuid =
            sqlx::query_scalar("SELECT manager_employment_id FROM employments WHERE id=$1")
                .bind(employee.into_uuid())
                .fetch_one(db.pool())
                .await
                .unwrap();
        assert_eq!(company_manager, boss.into_uuid());

        // A cooperating department receives only the question and the selected file.
        let partner = org
            .create_department(root.department_id, "独立核查", "")
            .await
            .unwrap();
        let other = Assignment {
            department_id: partner.id,
            ..job
        };
        let (helper, h) = org.hire(profile("核查甲"), other).await.unwrap();
        let (guest, g) = org.hire(profile("核查乙"), other).await.unwrap();
        let recipient = h.snapshot().id;
        let attachment = upload(db, Employee(employee), "公开核查样本").await;
        let request=json!({"action":"request_support","recipients":[recipient.into_uuid(),g.snapshot().id.into_uuid()],
            "topic":"复查样本","minutes":15,"materials":[attachment],"progress":"不向协助人透露的进度"}).to_string();
        let (out, raw) = action::decision(&resumed, &request).unwrap();
        db.checkpoint(&resumed, &step(out, &raw)).await.unwrap();
        db.advance_plans().await.unwrap();
        assert!(db.next_job(staff.id).await.unwrap().is_none());
        assert!(db.resume_execution(employee, resumed.id).await.is_err());
        let help = db.next_job(helper.id).await.unwrap().unwrap();
        assert!(help.prompt.contains("公开核查样本") && !help.prompt.contains("不向协助人透露"));
        assert!(!help.prompt.contains("指定的原版本"));
        assert!(help.coordination.as_ref().unwrap()["project"].is_null());
        assert!(db.project(Employee(recipient), project).await.is_err());
        assert!(db.original(Employee(recipient), version).await.is_err());
        assert!(db.project_inputs(&help).await.unwrap().is_empty());
        assert!(!action::available(&help).contains(&"invite_project"));
        let decide = |j: &ai_company_application::runtime::Job, raw: &str| {
            let (o, text) = action::decision(j, raw).unwrap();
            step(o, &text)
        };
        let decline = db.next_job(guest.id).await.unwrap().unwrap();
        db.checkpoint(
            &decline,
            &decide(&decline, r#"{"action":"decline_support"}"#),
        )
        .await
        .unwrap();
        db.advance_plans().await.unwrap();
        assert!(db.next_job(staff.id).await.unwrap().is_none());
        db.checkpoint(&help, &decide(&help, r#"{"action":"check_support"}"#))
            .await
            .unwrap();
        let checking = db.next_job(helper.id).await.unwrap().unwrap();
        assert_eq!(
            db.project_inputs(&checking).await.unwrap(),
            vec![("参考.txt".into(), b"abc".to_vec())]
        );
        db.checkpoint(
            &checking,
            &decide(&checking, r#"{"action":"done","progress":"核查完成"}"#),
        )
        .await
        .unwrap();
        db.advance_plans().await.unwrap();
        assert!(db.original(Employee(recipient), attachment).await.is_err());
        let again = db.next_job(staff.id).await.unwrap().unwrap();
        assert_eq!(again.id, resumed.id);
        let answers = &again.coordination.as_ref().unwrap()["support"];
        assert_eq!(answers.as_array().unwrap().len(), 2);
        assert!(
            answers.to_string().contains("核查完成") && answers.to_string().contains("cancelled")
        );
        let ownership:(Uuid,Uuid)=sqlx::query_as("SELECT assignee,project_department_id FROM tasks t JOIN runtime_jobs j ON j.task_id=t.id WHERE j.id=$1")
            .bind(again.id).fetch_one(db.pool()).await.unwrap();
        assert_eq!(
            ownership,
            (employee.into_uuid(), root.department_id.into_uuid())
        );
        db.checkpoint(&again, &decide(&again, &request))
            .await
            .unwrap();
        db.advance_plans().await.unwrap();
        let late = db.next_job(helper.id).await.unwrap().unwrap();
        sqlx::query("UPDATE employee_plans SET support_until=now()-interval '1 minute' WHERE support_origin=$1 AND closed_at IS NULL")
            .bind(again.id).execute(db.pool()).await.unwrap();
        assert!(db.check_execution(&late).await.is_err());
        db.advance_plans().await.unwrap();
        let back = db.next_job(staff.id).await.unwrap().unwrap();
        assert!(back.coordination.as_ref().unwrap()["support"]
            .to_string()
            .contains("obsolete"));
        assert!(db
            .change_project(Human(owner), project, Change::Archive)
            .await
            .is_err());
    }
    with_db(check).await;
}

#[tokio::test]
async fn teams_are_local_and_only_official_department_orders_create_new_teams() {
    use ai_company_application::runtime::Work;
    use ai_company_domain::task::Action;
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        org.set_department_leader(root.department_id, 1, Some(boss))
            .await
            .unwrap();
        let owner = owner(db).await;
        let a = org
            .create_department(root.department_id, "第一部", "")
            .await
            .unwrap();
        let b = org
            .create_department(root.department_id, "第二部", "")
            .await
            .unwrap();
        let one = Assignment {
            department_id: a.id,
            manager_id: Some(boss),
            ..root
        };
        let two = Assignment {
            department_id: b.id,
            ..one
        };
        let (_, left) = org.hire(profile("甲主管"), one).await.unwrap();
        let (manager, right) = org.hire(profile("乙主管"), two).await.unwrap();
        let left = left.snapshot().id;
        let right = right.snapshot().id;
        org.set_department_leader(a.id, 1, Some(left))
            .await
            .unwrap();
        org.set_department_leader(b.id, 1, Some(right))
            .await
            .unwrap();
        // Even an explicit company reporting line does not allow direct reassignment.
        let (employee, person) = org.hire(profile("第二部专员"), two).await.unwrap();
        let specialist = person.snapshot().id;
        let source = Source::initial();
        let pid = source.id;
        let new = |members| NewProject {
            id: pid,
            name: "独立交付".into(),
            lead: boss.into_uuid(),
            members,
        };
        assert!(db
            .create_project(owner, new(vec![left.into_uuid()]))
            .await
            .is_err());
        db.create_project(owner, new(vec![])).await.unwrap();
        for minutes in [None, Some(15)] {
            for op in [
                Change::Invite {
                    employee: left.into_uuid(),
                    reports_to: None,
                    support_minutes: minutes,
                },
                Change::Assign {
                    employee: left.into_uuid(),
                    reports_to: None,
                    support_minutes: minutes,
                },
            ] {
                assert!(db.change_project(Human(owner), pid, op).await.is_err());
            }
        }
        assert!(sqlx::query("INSERT INTO project_members(project_id,employee,reports_to,status) VALUES($1,$2,$3,'active')")
            .bind(pid).bind(left.into_uuid()).bind(boss.into_uuid()).execute(db.pool()).await.is_err());
        let proposal = |parent, candidate| Proposal {
            parent,
            candidate,
            objective: "核查".into(),
            criteria: "明确".into(),
            dependencies: vec![],
        };
        db.publish_requirement(
            Human(owner),
            source.clone(),
            Requirement {
                content: "核对记录".into(),
                fragments: vec![Fragment {
                    key: "r".into(),
                    text: "核对记录".into(),
                }],
            },
        )
        .await
        .unwrap();
        let brief = TaskBrief {
            source: Some(source),
            refs: vec!["r".into()],
            outputs: vec!["记录".into()],
            checks: vec![],
            spec_refs: vec![],
        };
        let sub = || {
            Some(TaskBrief {
                source: None,
                ..brief.clone()
            })
        };
        let main = TaskService::new(db, Human(owner))
            .propose_delivery(None, proposal(None, boss), Some(brief.clone()), true)
            .await
            .unwrap();
        let top = TaskService::new(db, Employee(boss));
        top.change(main.id, 1, Action::Accept).await.unwrap();
        assert!(top
            .propose_brief(None, proposal(Some(main.id), specialist), sub())
            .await
            .is_err());
        let first = top
            .propose_brief(None, proposal(Some(main.id), left), sub())
            .await
            .unwrap();
        let second = top
            .propose_brief(None, proposal(Some(main.id), right), sub())
            .await
            .unwrap();
        let local = TaskService::new(db, Employee(left));
        let accepted = local.change(first.id, 1, Action::Accept).await.unwrap();
        assert!(top
            .change(first.id, accepted.version, Action::OfferTransfer(right))
            .await
            .is_err());
        assert!(local
            .propose_brief(None, proposal(Some(first.id), specialist), sub())
            .await
            .is_err());
        assert!(db
            .change_project(
                Employee(left),
                pid,
                Change::Invite {
                    employee: specialist.into_uuid(),
                    reports_to: Some(right.into_uuid()),
                    support_minutes: None
                }
            )
            .await
            .is_err());
        assert!(db
            .change_project(
                Employee(left),
                pid,
                Change::Invite {
                    employee: specialist.into_uuid(),
                    reports_to: None,
                    support_minutes: Some(20)
                }
            )
            .await
            .is_err());
        let peer = TaskService::new(db, Employee(right));
        peer.change(second.id, 1, Action::Accept).await.unwrap();
        let id = db.enqueue(right, Work::Plan(second.id)).await.unwrap();
        let mut plan = db.next_job(manager.id).await.unwrap().unwrap();
        let invite = json!({"action":"invite_project","employee":specialist.into_uuid(),"progress":"邀请同部门专员"}).to_string();
        for reply in ["decline_project", "accept_project"] {
            let data: Value = serde_json::from_str(&plan.prompt).unwrap();
            assert_eq!(data["direct_reports"], json!([]));
            let (out, body) = action::decision(&plan, &invite).unwrap();
            db.checkpoint(&plan, &step(out, &body)).await.unwrap();
            assert_eq!(
                db.status(right, id).await.unwrap().unwrap().state,
                "waiting"
            );
            assert!(db.resume(right, id).await.is_err());
            assert!(peer
                .tasks()
                .await
                .unwrap()
                .iter()
                .all(|t| t.parent != Some(second.id)));
            assert!(peer
                .propose_brief(None, proposal(Some(second.id), specialist), sub())
                .await
                .is_err());

            db.advance_plans().await.unwrap();
            let invitation = db.next_job(employee.id).await.unwrap().unwrap();
            let (out, body) =
                action::decision(&invitation, &json!({"action":reply}).to_string()).unwrap();
            db.checkpoint(&invitation, &step(out, &body)).await.unwrap();
            assert_eq!(db.status(right, id).await.unwrap().unwrap().state, "ready");
            plan = db.next_job(manager.id).await.unwrap().unwrap();
            assert_eq!(plan.id, id);
        }
        let data: Value = serde_json::from_str(&plan.prompt).unwrap();
        assert_eq!(
            data["direct_reports"][0]["id"],
            specialist.into_uuid().to_string()
        );
        let local_members = |v: Value| v["members"].as_array().unwrap().len();
        assert_eq!(
            local_members(db.project(Employee(left), pid).await.unwrap()),
            1
        );
        assert_eq!(
            local_members(db.project(Employee(boss), pid).await.unwrap()),
            1
        );
        assert_eq!(
            local_members(db.project(Employee(right), pid).await.unwrap()),
            2
        );
        assert!(db
            .change_project(
                Employee(left),
                pid,
                Change::Remove {
                    employee: specialist.into_uuid()
                }
            )
            .await
            .is_err());
        let work = peer
            .propose_brief(None, proposal(Some(second.id), specialist), sub())
            .await
            .unwrap();
        let dept: Uuid = sqlx::query_scalar("SELECT project_department_id FROM tasks WHERE id=$1")
            .bind(work.id.into_uuid())
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(dept, b.id.into_uuid());
    }
    with_db(check).await;
}

#[tokio::test]
async fn revisions_append_impact_issues_and_restoring_an_accepted_stage_are_versioned() {
    use ai_company_application::project::{ExtraWork, Iteration::*};
    use ai_company_domain::{identity::TaskId, task::Action::*};
    async fn check(db: &Database) {
        let (org, root, head) = setup(db).await;
        let (_, member) = org
            .hire(
                profile("专员"),
                Assignment {
                    manager_id: Some(head),
                    ..root
                },
            )
            .await
            .unwrap();
        let staff = member.snapshot().id;
        let human = owner(db).await;
        let h = Human(human);
        let manager = Employee(head);
        let boss = TaskService::new(db, manager);
        let reviewer = TaskService::new(db, h);
        let worker = TaskService::new(db, Employee(staff));
        let source = Source::initial();
        let pid = source.id;
        db.create_project(
            human,
            NewProject {
                id: pid,
                name: "项目迭代".into(),
                lead: head.into_uuid(),
                members: vec![staff.into_uuid()],
            },
        )
        .await
        .unwrap();
        let requirement = |text: &str| Requirement {
            content: text.into(),
            fragments: vec![Fragment {
                key: "a".into(),
                text: text.into(),
            }],
        };
        let brief = |source| TaskBrief {
            source,
            refs: vec!["a".into()],
            outputs: vec!["result".into()],
            checks: vec![],
            spec_refs: vec![],
        };
        db.publish_requirement(h, source.clone(), requirement("第一版"))
            .await
            .unwrap();
        let main = reviewer
            .propose_brief(
                None,
                Proposal {
                    candidate: head,
                    parent: None,
                    objective: "报告".into(),
                    criteria: "明确".into(),
                    dependencies: vec![],
                },
                Some(brief(Some(source))),
            )
            .await
            .unwrap()
            .id;
        let accept = |task| async move {
            let boss = TaskService::new(db, manager);
            let accepted = boss.change(task, 1, Accept).await.unwrap();
            boss.change(task, accepted.version, RecordKickoff("决定分工".into()))
                .await
                .unwrap()
                .version
        };
        let first = main.into_uuid();
        let mut v = accept(main).await;
        let revision = |root, expected| Revision {
            root,
            expected,
            reason: "追加要求".into(),
            objective: "更新报告".into(),
            criteria: "完整".into(),
            requirement: requirement("修订内容"),
            brief: brief(None),
        };
        assert!(db
            .iteration(manager, pid, revision(first, v))
            .await
            .is_err());
        db.iteration(h, pid, revision(first, v)).await.unwrap();
        assert!(db.iteration(h, pid, revision(first, v)).await.is_err());
        v += 1;
        let append = |expected, dependencies| Append {
            parent: first,
            expected,
            work: Box::new(ExtraWork {
                employee: staff.into_uuid(),
                objective: "核对".into(),
                criteria: "准确".into(),
                brief: brief(None),
                bindings: vec![],
                dependencies,
            }),
        };
        let mut ids = vec![];
        let outputs = || [("result".into(), json!("完成"))].into_iter().collect();
        for _ in 0..3 {
            let deps = ids.last().copied().into_iter().collect();
            let entry = db.iteration(manager, pid, append(v, deps)).await.unwrap();
            assert!(db.iteration(manager, pid, append(v, vec![])).await.is_err());
            v += 1;
            let id: Uuid = serde_json::from_value(entry["id"].clone()).unwrap();
            ids.push(id);
            let task = TaskId::from_uuid(id);
            worker.change(task, 1, Accept).await.unwrap();
            assert!(worker
                .submit(
                    task,
                    2,
                    "无存储".into(),
                    [(
                        "result".into(),
                        json!({"ref_type":"git_ref","commit":"a".repeat(40)})
                    )]
                    .into_iter()
                    .collect()
                )
                .await
                .is_err());
            worker
                .submit(task, 2, "已完成".into(), outputs())
                .await
                .unwrap();
            boss.change(task, 3, Approve(None)).await.unwrap();
        }
        // The new package can consume a value from an already approved sibling.
        let mut extra = append(v, vec![]);
        let Append { ref mut work, .. } = extra else {
            unreachable!()
        };
        work.bindings
            .push(ai_company_application::delivery::Binding {
                expected: 1,
                source: ids[2],
                output: "result".into(),
                input: "prior".into(),
                kind: "text".into(),
                required_at: "execute".into(),
            });
        work.bindings
            .push(ai_company_application::delivery::Binding {
                expected: 2,
                source: ids[2],
                output: "result".into(),
                input: "late".into(),
                kind: "text".into(),
                required_at: "integrate".into(),
            });
        let last = db.iteration(manager, pid, extra).await.unwrap();
        v += 1;
        let bound = TaskId::from_uuid(serde_json::from_value(last["id"].clone()).unwrap());
        worker.change(bound, 3, Accept).await.unwrap();
        let seat = db
            .enqueue(staff, ai_company_application::runtime::Work::Execute(bound))
            .await
            .unwrap();
        let employee_agent = member.snapshot().agent_id;
        let current = db.next_job(employee_agent).await.unwrap().unwrap();
        assert_eq!(seat, current.id);
        let ctx: Value = serde_json::from_str(&current.prompt).unwrap();
        assert_eq!(ctx["resolved_inputs"]["late"], "完成");
        assert!(db
            .enqueue(head, ai_company_application::runtime::Work::Execute(bound))
            .await
            .is_err());
        worker
            .submit(bound, 4, "核对".into(), outputs())
            .await
            .unwrap();
        boss.change(bound, 5, Approve(None)).await.unwrap();
        assert!(db.check_execution(&current).await.is_err());
        let problem = db
            .iteration(
                manager,
                pid,
                Report {
                    task_id: ids[0],
                    description: "需补充依据".into(),
                },
            )
            .await
            .unwrap();
        let reopen = |affected| Reopen {
            parent: first,
            expected: v,
            task_id: ids[0],
            affected,
            reason: "第一项须修订".into(),
        };
        assert!(db
            .iteration(manager, pid, reopen(vec![ids[1]]))
            .await
            .is_err());
        let mut affected = ids[1..].to_vec();
        affected.push(bound.into_uuid());
        let response = db.iteration(manager, pid, reopen(affected)).await.unwrap();
        assert_eq!(response["reopened"].as_array().unwrap().len(), 4);
        v += 1;
        assert!(worker
            .submit(TaskId::from_uuid(ids[2]), 5, "提前交付".into(), outputs())
            .await
            .is_err());
        for id in ids {
            let task = TaskId::from_uuid(id);
            worker
                .submit(task, 5, "修正".into(), outputs())
                .await
                .unwrap();
            boss.change(task, 6, Approve(None)).await.unwrap();
        }
        worker
            .submit(bound, 7, "复核新版本".into(), outputs())
            .await
            .unwrap();
        boss.change(bound, 8, Approve(None)).await.unwrap();
        let info = db.project(h, pid).await.unwrap();
        assert_eq!(info["issues"][0]["id"], problem["id"]);
        assert_eq!(info["issues"][0]["resolved_version"], 7);
        use ai_company_application::delivery::{DeliveryStore, Verification};
        let report = || Verification {
            method: "人工核查".into(),
            outcome: "passed".into(),
            evidence: "原件一致".into(),
        };
        boss.submit_checked(main, v, "阶段一".into(), outputs(), Some(report()))
            .await
            .unwrap();
        let verify = |version| Verify {
            task_id: main.into_uuid(),
            version,
            report: report(),
        };
        assert!(db
            .iteration(Employee(staff), pid, verify(v + 1))
            .await
            .is_err());
        assert!(db.iteration(h, pid, verify(v)).await.is_err());
        db.iteration(h, pid, verify(v + 1)).await.unwrap();
        let submission = db.submission(h, main, None).await.unwrap();
        assert_eq!(submission["checks"].as_array().unwrap().len(), 2);
        assert_eq!(
            submission["checks"][0]["employee"],
            head.into_uuid().to_string()
        );
        assert!(submission["checks"][1]["employee"].is_null());
        let ops = db.operations(human, pid, None).await.unwrap();
        assert_eq!(ops["waits"][0]["kind"], "review");
        reviewer.change(main, v + 1, Approve(None)).await.unwrap();
        let next = db.iteration(h, pid, revision(first, v + 2)).await.unwrap();
        assert_eq!(next["revision"], 3);
        let second: Uuid = serde_json::from_value(next["id"].clone()).unwrap();
        let restore = || Restore {
            current: second,
            stage: first,
            reason: "恢复上一阶段".into(),
        };
        assert!(db.iteration(h, pid, restore()).await.is_err());
        let follow = TaskId::from_uuid(second);
        let accepted = accept(follow).await;
        boss.submit(follow, accepted, "阶段二".into(), outputs())
            .await
            .unwrap();
        reviewer
            .change(follow, accepted + 1, Approve(None))
            .await
            .unwrap();
        assert!(db.iteration(manager, pid, restore()).await.is_err());
        db.iteration(h, pid, restore()).await.unwrap();
        let after = db.project(h, pid).await.unwrap();
        assert_eq!(after["selected_stage"], first.to_string());
        assert_eq!(after["stages"][1]["base"], first.to_string());
        assert_eq!(after["stages"].as_array().unwrap().len(), 2);
        assert!(db.iteration(h, pid, restore()).await.is_err());
    }
    with_db(check).await;
}

#[tokio::test]
async fn cross_department_review_confirms_the_accepted_source_before_returning_work() {
    use ai_company_application::runtime::Work;
    use ai_company_domain::{identity::TaskId, task::Action};
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        org.set_department_leader(root.department_id, 1, Some(lead))
            .await
            .unwrap();
        let (author, provider) = org
            .hire(
                profile("计算员"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let provider = provider.snapshot().id;
        let dept = org
            .create_department(root.department_id, "制作部", "")
            .await
            .unwrap();
        let seat = Assignment {
            department_id: dept.id,
            manager_id: Some(lead),
            ..root
        };
        let (reviewer, manager) = org.hire(profile("制作负责人"), seat).await.unwrap();
        let manager = manager.snapshot().id;
        org.set_department_leader(dept.id, 1, Some(manager))
            .await
            .unwrap();
        let (artist, maker) = org
            .hire(
                profile("制作员"),
                Assignment {
                    manager_id: Some(manager),
                    ..seat
                },
            )
            .await
            .unwrap();
        let maker = maker.snapshot().id;
        let human = owner(db).await;
        let pid = db
            .create_project(
                human,
                NewProject {
                    id: Uuid::new_v4(),
                    name: "联合交付".into(),
                    lead: lead.into_uuid(),
                    members: vec![provider.into_uuid()],
                },
            )
            .await
            .unwrap();
        let [main, source, target, child] = std::array::from_fn(|_| Uuid::new_v4());
        for (id, parent, employee, output) in [
            (main, None, lead, "final"),
            (source, Some(main), provider, "answer"),
            (target, Some(main), manager, "poster"),
            (child, Some(target), maker, "poster"),
        ] {
            if id == target {
                sqlx::query(
                    "INSERT INTO project_members(project_id,employee,status,commission)
                    VALUES($1,$2,'active',$3)",
                )
                .bind(pid)
                .bind(manager.into_uuid())
                .bind(main)
                .execute(db.pool())
                .await
                .unwrap();
                db.change_project(
                    Human(human),
                    pid,
                    Change::Assign {
                        employee: maker.into_uuid(),
                        reports_to: Some(manager.into_uuid()),
                        support_minutes: None,
                    },
                )
                .await
                .unwrap();
            }
            let outputs = if id == source {
                vec![output, "budget"]
            } else {
                vec![output]
            };
            let brief = json!({"source":{"id":pid,"version":1},"inputs":[{"key":"a","text":"原文"}],"outputs":outputs,"checks":[]});
            sqlx::query("INSERT INTO tasks(id,parent_id,human_reviewer,objective,criteria,assignee,state,version,brief,autonomous,project_id)
                VALUES($1,$2,CASE WHEN $2 IS NULL THEN $3::uuid END,'交付','准确',$4,'working',1,$5,true,$6)")
                .bind(id).bind(parent).bind(human.into_uuid()).bind(employee.into_uuid()).bind(brief).bind(pid)
                .execute(db.pool()).await.unwrap();
        }
        // The other accepted field is reserved for integration, not the artist or this review.
        sqlx::query(
            "INSERT INTO task_bindings(target,input_name,source,output_name,kind,required_at)
            VALUES($1,'number',$2,'answer','integer','execute'),
                  ($1,'cost',$2,'budget','integer','integrate')",
        )
        .bind(target)
        .bind(source)
        .execute(db.pool())
        .await
        .unwrap();
        let original = TaskService::new(db, Employee(provider))
            .submit(
                TaskId::from_uuid(source),
                1,
                "核算".into(),
                [("answer".into(), json!(21)), ("budget".into(), json!(450))].into(),
            )
            .await
            .unwrap();
        TaskService::new(db, Employee(lead))
            .change(original.id, original.version, Action::Approve(None))
            .await
            .unwrap();
        let child = TaskId::from_uuid(child);
        db.enqueue(maker, Work::Execute(child)).await.unwrap();
        let execution = db.next_job(artist.id).await.unwrap().unwrap();
        let inputs = json!([{"input":"number", "source":source, "submission":original.version,
            "output":"answer", "department":"总部", "employee":provider.into_uuid(), "value":21}]);
        assert_eq!(execution.coordination.unwrap()["accepted_inputs"], inputs);
        TaskService::new(db, Employee(maker))
            .submit(
                child,
                1,
                "完成".into(),
                [("poster".into(), json!("21"))].into(),
            )
            .await
            .unwrap();
        db.enqueue(manager, Work::Review(child)).await.unwrap();
        let review = db.next_job(reviewer.id).await.unwrap().unwrap();
        assert_eq!(
            review.coordination.as_ref().unwrap()["accepted_inputs"],
            inputs
        );
        let ask = |version| {
            json!({"action":"request_input_review","source":source,
            "submission":version,"output":"answer","question":"是否考虑形状？","progress":"内部草稿"}).to_string()
        };
        let stale = ask(original.version + 1);
        db.checkpoint(&review, &step(Outcome::Coordinate, &stale))
            .await
            .unwrap();
        let review = db.next_job(reviewer.id).await.unwrap().unwrap();
        assert!(review.progress.contains("复核未发出"));
        let (out, raw) = action::decision(&review, &ask(original.version)).unwrap();
        db.checkpoint(&review, &step(out, &raw)).await.unwrap();
        db.advance_plans().await.unwrap();
        assert!(db.next_job(reviewer.id).await.unwrap().is_none());
        let help = db.next_job(author.id).await.unwrap().unwrap();
        assert!(help.prompt.contains("是否考虑形状") && help.prompt.contains("21"));
        assert!(!help.prompt.contains("内部草稿"));
        let (out, raw) = action::decision(
            &help,
            r#"{"action":"done","progress":"按形状选择，仍是21"}"#,
        )
        .unwrap();
        db.checkpoint(&help, &step(out, &raw)).await.unwrap();
        db.advance_plans().await.unwrap();
        let resumed = db.next_job(reviewer.id).await.unwrap().unwrap();
        assert_eq!(resumed.id, review.id);
        let data = resumed.coordination.unwrap();
        assert_eq!(
            data["support"][0]["employee"],
            provider.into_uuid().to_string()
        );
        assert_eq!(data["support"][0]["response"], "按形状选择，仍是21");
        assert!(data["support"][0]["title"]
            .as_str()
            .unwrap()
            .starts_with(&action::input_review_subject(&inputs[0])));
        assert_eq!(data["accepted_inputs"], inputs);
    }
    with_db(check).await;
}

#[tokio::test]
async fn owner_repairs_pending_dependencies_without_accepting_upstream() {
    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let assignment = Assignment {
            manager_id: Some(lead),
            ..root
        };
        let (_, manager) = org.hire(profile("部门负责人"), assignment).await.unwrap();
        let manager = manager.snapshot().id;
        let (agent, staff) = org.hire(profile("员工"), assignment).await.unwrap();
        let staff = staff.snapshot().id.into_uuid();
        let owner = owner(db).await;
        let actor = Human(owner);
        let pid = db
            .create_project(
                owner,
                NewProject {
                    id: Uuid::new_v4(),
                    name: "交接".into(),
                    lead: lead.into_uuid(),
                    members: vec![manager.into_uuid()],
                },
            )
            .await
            .unwrap();
        db.change_project(
            actor,
            pid,
            Change::Assign {
                employee: staff,
                reports_to: Some(manager.into_uuid()),
                support_minutes: None,
            },
        )
        .await
        .unwrap();
        let [parent, source, target, leaf] = std::array::from_fn(|_| Uuid::new_v4());
        let brief = json!({"source":{"id":pid,"version":1},"inputs":[{"key":"a","text":"原文"}],"outputs":["result"],"checks":[]});
        for (id, previous, employee) in [
            (parent, None, lead.into_uuid()),
            (source, Some(parent), manager.into_uuid()),
            (target, Some(parent), manager.into_uuid()),
            (leaf, Some(target), staff),
        ] {
            sqlx::query("INSERT INTO tasks(id,parent_id,human_reviewer,objective,criteria,assignee,state,version,brief,autonomous,project_id)
                VALUES($1,$2,CASE WHEN $2 IS NULL THEN $3::uuid END,'交付','准确',$4,'working',1,$5,true,$6)")
                .bind(id).bind(previous).bind(owner.into_uuid()).bind(employee).bind(&brief).bind(pid).execute(db.pool()).await.unwrap();
        }
        sqlx::query(
            "INSERT INTO task_bindings(target,input_name,source,output_name,kind,required_at)
            VALUES($1,'number',$2,'result','integer','execute')",
        )
        .bind(target)
        .bind(source)
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO task_input_transfers(target,input_name,required_at,manager,employee)
            VALUES($1,'number','execute',$2,$3)",
        )
        .bind(leaf)
        .bind(manager.into_uuid())
        .bind(staff)
        .execute(db.pool())
        .await
        .unwrap();
        let edge = |task, prerequisite, expected, required| {
            serde_json::from_value(json!({"action":"dependency",
            "task_id":task,"prerequisite":prerequisite,"expected":expected,"required":required,"reason":"核对开工条件"})).unwrap()
        };
        let replace = |expected, replacement: Value| {
            serde_json::from_value(json!({"action":"replace_input",
            "task_id":target,"expected":expected,"input":"number","replacement":replacement,"reason":"由所有者提供"})).unwrap()
        };
        let supplied = json!({"type":"owner","value":21});
        assert!(db
            .iteration(Employee(lead), pid, replace(1, supplied.clone()))
            .await
            .is_err());
        assert!(db
            .iteration(actor, pid, edge(source, target, 1, true))
            .await
            .is_err());
        assert!(db
            .iteration(actor, pid, edge(target, leaf, 1, true))
            .await
            .is_err());
        db.iteration(actor, pid, edge(target, source, 1, true))
            .await
            .unwrap();
        assert!(db
            .iteration(actor, pid, replace(1, supplied.clone()))
            .await
            .is_err());
        assert!(db
            .iteration(
                actor,
                pid,
                replace(2, json!({"type":"owner","value":"wrong"}))
            )
            .await
            .is_err());
        let audit = db
            .iteration(actor, pid, replace(2, supplied))
            .await
            .unwrap();
        assert_eq!(audit["previous"]["source"], json!(source));
        assert_eq!(audit["affected"], json!([leaf]));
        let pending = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM project_waits WHERE task=$1 AND source=$2",
            )
            .bind(target)
            .bind(source)
            .fetch_one(db.pool())
            .await
            .unwrap()
        };
        assert_eq!(pending().await, 1);
        db.iteration(actor, pid, edge(target, source, 3, false))
            .await
            .unwrap();
        assert_eq!(pending().await, 0);
        let binding =
            json!({"type":"binding","source":source,"output":"result","required_at":"execute"});
        db.iteration(actor, pid, replace(4, binding)).await.unwrap();
        assert_eq!(pending().await, 1);
        db.iteration(actor, pid, replace(5, json!({"type":"owner","value":23})))
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT state FROM tasks WHERE id=$1")
                .bind(source)
                .fetch_one(db.pool())
                .await
                .unwrap(),
            "working"
        );
        assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM audit_records WHERE target_id=$1 AND action='project.replace_input'")
            .bind(pid).fetch_one(db.pool()).await.unwrap(),3);
        db.advance_deliveries().await.unwrap();
        let work = db.next_job(agent.id).await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&work.prompt).unwrap()["resolved_inputs"]["number"],
            23
        );
        assert!(db
            .iteration(actor, pid, replace(6, json!({"type":"owner","value":24})))
            .await
            .is_err());
    }
    with_db(check).await;
}

#[tokio::test]
async fn folder_membership_is_stable_scoped_and_independent_from_attendance() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let assignment = Assignment {
            manager_id: Some(boss),
            ..root
        };
        let (_, leader) = org.hire(profile("一组"), assignment).await.unwrap();
        let (_, other) = org.hire(profile("二组"), assignment).await.unwrap();
        let (_, member) = org.hire(profile("成员"), assignment).await.unwrap();
        let (_, peer) = org.hire(profile("同事"), assignment).await.unwrap();
        let human = owner(db).await;
        let lead = leader.snapshot().id;
        let other = other.snapshot().id;
        let member = member.snapshot().id;
        let peer = peer.snapshot().id;
        let dept = org
            .create_department(root.department_id, "A/B:独立部门", "")
            .await
            .unwrap();
        let pid = Uuid::new_v4();
        db.create_project(
            human,
            NewProject {
                id: pid,
                name: "多目录".into(),
                lead: boss.into_uuid(),
                members: vec![lead.into_uuid(), other.into_uuid()],
            },
        )
        .await
        .unwrap();
        let owner_dirs = db.project(Human(human), pid).await.unwrap();
        let folders = owner_dirs["workspaces"].as_array().unwrap();
        assert_eq!(folders.len(), 2);
        assert!(folders.iter().any(|f| f["department"] == dept.name
            && !f["department_dir"].as_str().unwrap().contains(['/', ':'])));
        for (manager, employee) in [(lead, member), (other, peer)] {
            db.change_project(
                Human(human),
                pid,
                Change::Assign {
                    employee: employee.into_uuid(),
                    reports_to: Some(manager.into_uuid()),
                    support_minutes: None,
                },
            )
            .await
            .unwrap();
        }
        let dirs =
            async |person| db.project(Employee(person), pid).await.unwrap()["workspaces"].clone();
        let first = dirs(lead).await;
        assert_eq!(first, dirs(member).await);
        assert_ne!(first, dirs(peer).await);
        assert_eq!(first.as_array().unwrap().len(), 2);
        assert_eq!(dirs(boss).await.as_array().unwrap().len(), 1);
        db.change_project(Employee(member), pid, Change::Leave)
            .await
            .unwrap();
        assert!(db.project(Employee(member), pid).await.is_err());
        assert_eq!(first, dirs(lead).await);
    }
    with_db(check).await;
}

#[tokio::test]
async fn owner_can_recover_only_the_failed_seat_and_limit_only_automatic_dispatch() {
    use ai_company_application::{project::Operation::*, runtime::Work};
    async fn age_failure(db: &Database, id: Uuid) {
        sqlx::query("UPDATE runtime_jobs SET updated_at=now()-interval '1 minute' WHERE id=$1")
            .bind(id)
            .execute(db.pool())
            .await
            .unwrap();
    }

    async fn check(db: &Database) {
        let (org, root, lead) = setup(db).await;
        let (person, seat) = org
            .hire(
                profile("受邀人"),
                Assignment {
                    manager_id: Some(lead),
                    ..root
                },
            )
            .await
            .unwrap();
        let staff = seat.snapshot().id;
        let human = owner(db).await;
        let pid = Uuid::new_v4();
        let other = Uuid::new_v4();
        for id in [pid, other] {
            db.create_project(
                human,
                NewProject {
                    id,
                    name: "审阅".into(),
                    lead: lead.into_uuid(),
                    members: vec![],
                },
            )
            .await
            .unwrap();
        }
        let first = db
            .enqueue(
                staff,
                Work::Opening {
                    source: pid,
                    topic: "准备",
                    prior_jobs: &[],
                    discussion: "",
                    materials: &[],
                    summarize: false,
                },
            )
            .await
            .unwrap();
        let last = db
            .enqueue(
                lead,
                Work::Opening {
                    source: pid,
                    topic: "准备",
                    prior_jobs: &[first],
                    discussion: "",
                    materials: &[],
                    summarize: true,
                },
            )
            .await
            .unwrap();
        let config = |expected, paused, token_limit| {
            Some(Configure {
                expected,
                paused,
                slots: Some(1),
                idle_minutes: 10,
                token_limit,
            })
        };
        assert!(db
            .operations(
                HumanId::from_uuid(Uuid::new_v4()),
                pid,
                config(0, true, None)
            )
            .await
            .is_err());
        let state = db
            .operations(human, pid, config(0, true, None))
            .await
            .unwrap();
        assert_eq!(state["waits"][0]["awaiting"], staff.into_uuid().to_string());
        assert_eq!(state["waits"][0]["kind"], "speaker");
        assert!(db
            .operations(human, pid, config(0, false, None))
            .await
            .is_err());
        assert!(db.ready_agents().await.unwrap().is_empty());
        assert!(db.automatic_job(person.id).await.unwrap().is_none());
        assert_eq!(db.next_job(person.id).await.unwrap().unwrap().id, first);
        db.operations(human, pid, config(1, false, Some(10)))
            .await
            .unwrap();
        sqlx::query("UPDATE runtime_jobs SET updated_at=now()-interval '11 minutes' WHERE id=$1")
            .bind(first)
            .execute(db.pool())
            .await
            .unwrap();
        let state = db.operations(human, pid, None).await.unwrap();
        assert_eq!(
            state["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|j| j["stalled"] == true)
                .count(),
            1
        );
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        let slot = db.automation_permit(&job).await.unwrap().unwrap();
        assert!(db.automation_permit(&job).await.unwrap().is_none());
        assert!(db.ready_agents().await.unwrap().is_empty());
        drop(slot);
        let mut failure = step(Outcome::Failed, "private error");
        failure.input_tokens = 10;
        db.checkpoint(&job, &failure).await.unwrap();
        let state = db.operations(human, pid, None).await.unwrap();
        assert!(!state.to_string().contains("private error"));
        assert_eq!(state["tokens"], 10);
        let retry = |step| Some(Retry { job: first, step });
        assert!(db.operations(human, pid, retry(0)).await.is_err());
        assert!(db.operations(human, other, retry(1)).await.is_err());
        db.operations(human, pid, retry(1)).await.unwrap();
        assert!(db.operations(human, pid, retry(1)).await.is_err());
        assert!(db.ready_agents().await.unwrap().is_empty());
        db.operations(human, pid, config(2, false, None))
            .await
            .unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        // An interrupted tool may have written externally. Never replay it.
        let tracked = db.start_attempt(&job).await.unwrap();
        tracked
            .tool_started(Uuid::new_v4(), "write", chrono::Utc::now())
            .await
            .unwrap();
        tracked.checkpoint(&job, &failure).await.unwrap();
        age_failure(db, first).await;
        db.advance_deliveries().await.unwrap();
        assert_eq!(
            db.status(staff, first).await.unwrap().unwrap().state,
            "failed"
        );
        let state = db.operations(human, pid, None).await.unwrap();
        assert!(state["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|j| j["failures"] == 2));
        let pending = |state: &Value| {
            state["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|job| job["id"] == first.to_string())
                .unwrap()["recovery"]
                .clone()
        };
        let receipt = pending(&state);
        assert_eq!(receipt["step"], 2);
        assert_eq!(receipt["tools"][0]["tool"], "write");
        assert_eq!(receipt["tools"][0]["outcome"], "interrupted");
        let confirm = |attempt, note: &str| {
            Some(ConfirmRecovery {
                job: first,
                step: 2,
                attempt,
                note: note.into(),
            })
        };
        let attempt: Uuid = serde_json::from_value(receipt["attempt"].clone()).unwrap();
        assert!(db.operations(human, pid, retry(2)).await.is_err());
        assert!(db.resume(staff, first).await.is_err());
        assert!(db
            .operations(human, pid, confirm(attempt, " "))
            .await
            .is_err());
        assert!(db
            .operations(human, other, confirm(attempt, "已查"))
            .await
            .is_err());
        db.operations(human, pid, confirm(attempt, "已写入文件"))
            .await
            .unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        assert!(job.progress.contains("private error"));
        assert!(job.progress.contains("已写入文件"));
        // A crash after a successful receipt has no checkpoint. It must not
        // replay, even if the previous confirmation named the same step.
        let crash = db.start_attempt(&job).await.unwrap();
        let call = Uuid::new_v4();
        crash
            .tool_started(call, "shell", chrono::Utc::now())
            .await
            .unwrap();
        crash
            .tool_finished(call, "ok", Some(0), chrono::Utc::now())
            .await
            .unwrap();
        db.interrupt_unfinished_work().await.unwrap();
        db.interrupt_unfinished_work().await.unwrap();
        age_failure(db, first).await;
        db.advance_deliveries().await.unwrap();
        assert!(db.automatic_job(person.id).await.unwrap().is_none());
        let state = db.operations(human, pid, None).await.unwrap();
        let receipt = pending(&state);
        assert_eq!(receipt["step"], 3);
        assert_eq!(receipt["outcome"], "interrupted");
        assert_eq!(receipt["tools"][0]["outcome"], "ok");
        assert!(db
            .operations(human, pid, confirm(attempt, "旧记录"))
            .await
            .is_err());
        let current: Uuid = serde_json::from_value(receipt["attempt"].clone()).unwrap();
        db.operations(human, pid, confirm(current, "命令已执行"))
            .await
            .unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        assert_eq!(job.steps, 2);
        assert!(job.progress.contains("命令已执行"));
        assert!(job.progress.contains("已写入文件"));
        let unsaved = db.start_attempt(&job).await.unwrap();
        unsaved
            .tool_started(Uuid::new_v4(), "edit", chrono::Utc::now())
            .await
            .unwrap();
        unsaved.abandon_attempt("checkpoint_error").await.unwrap();
        assert!(db.automatic_job(person.id).await.unwrap().is_none());
        let receipt = pending(&db.operations(human, pid, None).await.unwrap());
        assert_eq!(receipt["outcome"], "checkpoint_error");
        let current: Uuid = serde_json::from_value(receipt["attempt"].clone()).unwrap();
        db.operations(human, pid, confirm(current, "编辑未发生"))
            .await
            .unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        let read = db.start_attempt(&job).await.unwrap();
        read.tool_started(Uuid::new_v4(), "read", chrono::Utc::now())
            .await
            .unwrap();
        read.tool_started(Uuid::new_v4(), "coordination", chrono::Utc::now())
            .await
            .unwrap();
        let denied = Uuid::new_v4();
        read.tool_started(denied, "write", chrono::Utc::now())
            .await
            .unwrap();
        read.tool_finished(denied, "denied", None, chrono::Utc::now())
            .await
            .unwrap();
        db.interrupt_unfinished_work().await.unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        // An interrupted turn without any tool remains safe to resume.
        db.start_attempt(&job).await.unwrap();
        db.interrupt_unfinished_work().await.unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        // A committed continuation is safe only when the write has a receipt.
        let committed = db.start_attempt(&job).await.unwrap();
        let call = Uuid::new_v4();
        committed
            .tool_started(call, "pwsh", chrono::Utc::now())
            .await
            .unwrap();
        committed
            .tool_finished(call, "ok", Some(0), chrono::Utc::now())
            .await
            .unwrap();
        committed
            .checkpoint(&job, &step(Outcome::Continue, "已保存"))
            .await
            .unwrap();
        db.interrupt_unfinished_work().await.unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        assert_eq!(job.progress, "已保存");
        let uncertain = db.start_attempt(&job).await.unwrap();
        uncertain
            .tool_started(Uuid::new_v4(), "pwsh", chrono::Utc::now())
            .await
            .unwrap();
        uncertain
            .checkpoint(&job, &step(Outcome::Continue, "等待结果"))
            .await
            .unwrap();
        assert!(db.automatic_job(person.id).await.unwrap().is_none());
        let receipt = pending(&db.operations(human, pid, None).await.unwrap());
        assert_eq!(receipt["tools"][0]["outcome"], "unknown");
        db.operations(
            human,
            pid,
            Some(ConfirmRecovery {
                job: first,
                step: job.steps + 1,
                attempt: serde_json::from_value(receipt["attempt"].clone()).unwrap(),
                note: "已检查命令结果".into(),
            }),
        )
        .await
        .unwrap();
        let job = db.automatic_job(person.id).await.unwrap().unwrap();
        db.checkpoint(&job, &step(Outcome::Done, "公开意见"))
            .await
            .unwrap();
        let next = db.ready_agents().await.unwrap();
        assert_eq!(next.len(), 1);
        let mut summary = db.automatic_job(next[0]).await.unwrap().unwrap();
        assert_eq!(summary.id, last);
        assert!(summary.prompt.contains("公开意见"));

        for (index, (cause, delay)) in [
            (None, 2),
            (Some("timeout"), 10),
            (Some("runtime_error"), 30),
            (None, 0),
        ]
        .into_iter()
        .enumerate()
        {
            db.start_attempt(&summary)
                .await
                .unwrap()
                .checkpoint_attempt(&summary, &failure, None, None, cause)
                .await
                .unwrap();
            let state = db.operations(human, pid, None).await.unwrap();
            let seat = &state["jobs"][0];
            if delay == 0 {
                assert!(seat["retry_at"].is_null());
            } else {
                let time = |field: &str| {
                    chrono::DateTime::parse_from_rfc3339(seat[field].as_str().unwrap()).unwrap()
                };
                assert_eq!((time("retry_at") - time("updated_at")).num_seconds(), delay);
            }
            age_failure(db, last).await;
            if index == 0 {
                for settings in [config(3, true, None), config(4, false, Some(1))] {
                    db.operations(human, pid, settings).await.unwrap();
                    db.advance_deliveries().await.unwrap();
                    assert_eq!(
                        db.status(lead, last).await.unwrap().unwrap().state,
                        "failed"
                    );
                }
                db.operations(human, pid, config(5, false, None))
                    .await
                    .unwrap();
            }
            db.advance_deliveries().await.unwrap();
            let status = db.status(lead, last).await.unwrap().unwrap();
            assert_eq!(status.steps, index as i64 + 1);
            if delay == 0 {
                assert_eq!(status.state, "failed");
            } else {
                assert_eq!(status.state, "ready");
                summary = db.automatic_job(next[0]).await.unwrap().unwrap();
                assert_eq!(summary.id, last);
                assert_eq!(summary.progress, failure.progress);
            }
        }
    }
    with_db(check).await;
}

#[tokio::test]
async fn git_output_authority_tracks_live_jobs_and_freezes_only_the_assigned_output() {
    use ai_company_application::{delivery::OutputStore, runtime::Work};
    use ai_company_domain::task::Action::*;
    use std::sync::Arc;

    struct ScopedStore {
        project: Uuid,
        child: (Uuid, Uuid),
        parent: (Uuid, Uuid),
        git: Value,
        snapshot: Value,
    }
    impl OutputStore for ScopedStore {
        fn freeze(&self, _: Option<Uuid>, _: &Value, _: &Value) -> Option<Value> {
            None
        }

        fn freeze_submission(
            &self,
            project: Option<Uuid>,
            workspace: &Value,
            task: Uuid,
            employee: Uuid,
            key: &str,
            reference: &Value,
        ) -> Option<Value> {
            if project != Some(self.project)
                || workspace["project_id"] != self.project.to_string()
                || workspace["employee"] != employee.to_string()
            {
                return None;
            }
            let published =
                (task, employee) == self.child && key == "source" && reference == &self.git;
            let forwarded =
                (task, employee) == self.parent && key == "release" && reference == &self.snapshot;
            (published || forwarded).then(|| self.snapshot.clone())
        }
    }

    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let (agent, seat) = org
            .hire(
                profile("开发"),
                Assignment {
                    manager_id: Some(boss),
                    ..root
                },
            )
            .await
            .unwrap();
        let staff = seat.snapshot().id;
        let human = owner(db).await;
        let source = Source::initial();
        let project = source.id;
        db.create_project(
            human,
            NewProject {
                id: project,
                name: "交付范围".into(),
                lead: boss.into_uuid(),
                members: vec![staff.into_uuid()],
            },
        )
        .await
        .unwrap();
        db.publish_requirement(
            Human(human),
            source.clone(),
            Requirement {
                content: "交付源码".into(),
                fragments: vec![Fragment {
                    key: "a".into(),
                    text: "交付源码".into(),
                }],
            },
        )
        .await
        .unwrap();
        let proposal = |parent, candidate| Proposal {
            parent,
            candidate,
            objective: "交付源码".into(),
            criteria: "可还原".into(),
            dependencies: vec![],
        };
        let brief = |source, key: &str| {
            Some(TaskBrief {
                source,
                refs: vec!["a".into()],
                outputs: vec![key.into()],
                checks: vec![],
                spec_refs: vec![],
            })
        };
        let main = TaskService::new(db, Human(human))
            .propose_brief(None, proposal(None, boss), brief(Some(source), "release"))
            .await
            .unwrap()
            .id;
        let lead = TaskService::new(db, Employee(boss));
        lead.change(main, 1, Accept).await.unwrap();
        let kickoff = lead
            .change(main, 2, RecordKickoff("确认分工".into()))
            .await
            .unwrap();
        let child = lead
            .propose_brief(None, proposal(Some(main), staff), brief(None, "source"))
            .await
            .unwrap()
            .id;
        TaskService::new(db, Employee(staff))
            .change(child, 1, Accept)
            .await
            .unwrap();

        db.enqueue(staff, Work::Execute(child)).await.unwrap();
        let mut job = db.next_job(agent.id).await.unwrap().unwrap();
        let expected = Some((project, child.into_uuid()));
        job.prompt = json!({"project_id":Uuid::new_v4(),"task_id":main.into_uuid()}).to_string();
        job.coordination = Some(json!({"project":{"id":Uuid::new_v4()}}));
        assert_eq!(db.git_output_scope(&job).await.unwrap(), expected);
        job.employment = boss;
        assert_eq!(db.git_output_scope(&job).await.unwrap(), None);
        job.employment = staff;
        job.purpose = "integrate".into();
        assert_eq!(db.git_output_scope(&job).await.unwrap(), None);
        job.purpose = "execute".into();
        db.pause(staff, job.id).await.unwrap();
        job.steps += 1;
        assert_eq!(db.git_output_scope(&job).await.unwrap(), None);
        db.resume(staff, job.id).await.unwrap();
        assert_eq!(db.git_output_scope(&job).await.unwrap(), expected);
        job.steps -= 1;
        assert_eq!(db.git_output_scope(&job).await.unwrap(), None);

        let git = json!({"ref_type":"git_ref","commit":"a".repeat(40)});
        let snapshot = json!({"ref_type":"manifest","manifest_id":"mf_test",
            "root_sha256":"b".repeat(64),"file_count":1,"total_bytes":42});
        let configured = db.clone().with_output_store(Arc::new(ScopedStore {
            project,
            child: (child.into_uuid(), staff.into_uuid()),
            parent: (main.into_uuid(), boss.into_uuid()),
            git: git.clone(),
            snapshot: snapshot.clone(),
        }));
        let worker = TaskService::new(&configured, Employee(staff));
        let lead = TaskService::new(&configured, Employee(boss));
        let submit = |key: &str, value: Value| [(key.to_owned(), value)].into();
        worker
            .submit(child, 2, "已提交".into(), submit("source", git.clone()))
            .await
            .unwrap();
        job.steps += 1;
        assert_eq!(db.git_output_scope(&job).await.unwrap(), None);

        db.enqueue(boss, Work::Review(child)).await.unwrap();
        let reviewer = db.ready_agents().await.unwrap()[0];
        let review = db.next_job(reviewer).await.unwrap().unwrap();
        assert_eq!(review.purpose, "review");
        assert_eq!(db.git_output_scope(&review).await.unwrap(), None);
        lead.change(child, 3, Approve(None)).await.unwrap();
        db.enqueue(boss, Work::Integrate(main)).await.unwrap();
        let integration = db.next_job(reviewer).await.unwrap().unwrap();
        assert_eq!(
            db.git_output_scope(&integration).await.unwrap(),
            Some((project, main.into_uuid()))
        );

        // A different commit has no child snapshot and must not fall back to generic freezing.
        let other = json!({"ref_type":"git_ref","commit":"c".repeat(40)});
        assert!(lead
            .submit(
                main,
                kickoff.version,
                "未授权".into(),
                submit("release", other)
            )
            .await
            .is_err());
        let result = lead
            .submit(main, kickoff.version, "转交".into(), submit("release", git))
            .await
            .unwrap();
        let frozen: Value = sqlx::query_scalar(
            "SELECT snapshots FROM task_submissions WHERE task_id=$1 AND version=$2",
        )
        .bind(main.into_uuid())
        .bind(result.version)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(frozen["release"], snapshot);
    }
    with_db(check).await;
}
