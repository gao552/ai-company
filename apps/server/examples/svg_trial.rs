#[path = "../src/company.rs"]
mod company;
#[path = "../src/runtime.rs"]
mod runtime;
use ai_company_application::{
    context::{Fragment, Requirement, Source, TaskBrief},
    delivery::{Binding, DeliveryStore},
    organization::{Assignment, EmployeeProfile, OrganizationService},
    runtime::{RuntimeStore, Work},
    task::{Proposal, TaskService, TaskStore},
};
use ai_company_domain::{
    task::{Action::*, Participant::*},
    EmploymentId, HumanId,
};
use ai_company_persistence::Database;
use anyhow::{ensure, Result};
use serde_json::json;
use std::{env, sync::Arc, time::Duration};

async fn decide(db: &Database, e: EmploymentId, work: Work<'_>, label: &str) -> Result<String> {
    let id = db.enqueue(e, work).await?;
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let s = db.status(e, id).await?.unwrap();
        if s.state == "ready" {
            continue;
        }
        let waiting = matches!(work, Work::Plan(_)) && s.state == "waiting";
        ensure!(
            s.state == "done" || waiting,
            "{}: {} {}",
            label,
            s.state,
            s.progress
        );
        println!(
            "{}",
            json!({"label":label,"state":s.state,"progress":s.progress,"input":s.input_tokens,"output":s.output_tokens})
        );
        if let Work::Execute(task) = work {
            let runs = db.work_files(e, task).await?;
            if let Some(svg) = runs[0]["files"]["result.svg"].as_str() {
                return Ok(svg.to_owned());
            }
        }
        return Ok(s.progress);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let url = env::var("TRIAL_DB")?;
    ensure!(
        url.starts_with("postgres://tester:")
            && url.contains("@127.0.0.1:")
            && url.ends_with("/svg_trial")
    );
    let db = Arc::new(
        Database::connect(&url, 6)
            .await?
            .with_output_store(Arc::new(runtime::Workspace)),
    );
    db.migrate("migrations").await?;
    let live = env::var("TRIAL_DELIVERY").as_deref() == Ok("1");
    let human: HumanId = if live {
        use ai_company_application::ports::CredentialStore;
        let token = db.init_owner("trial").await?;
        db.authenticate(&token).await?.unwrap().human
    } else {
        env::var("TRIAL_HUMAN")?.parse()?
    };
    let org = OrganizationService::new(db.as_ref(), human);
    let (_, root) = org.initialize("虚拟画室", "", "总办").await?;
    let mut staff = vec![];
    let mut departments = vec![];
    for (name, department, title) in [
        ("阿岚", "总办", "副 CEO"),
        ("小七", "算法部", "算法负责人"),
        ("青羽", "美术部", "美术负责人"),
    ] {
        let dept = if staff.is_empty() {
            root.clone()
        } else {
            org.create_department(root.id, department, "").await?
        };
        let role = org.create_position(title, vec![]).await?;
        let (_, emp) = org
            .hire(
                EmployeeProfile {
                    name: name.into(),
                    biography: String::new(),
                    personality: String::new(),
                },
                Assignment {
                    department_id: dept.id,
                    position_id: role.id,
                    manager_id: staff.first().copied(),
                },
            )
            .await?;
        let id = emp.snapshot().id;
        org.set_department_leader(dept.id, dept.version, Some(id))
            .await?;
        departments.push(dept.id);
        staff.push(id);
    }
    let d = db.as_ref();
    let settings =
        runtime::Settings::load()?.ok_or_else(|| anyhow::anyhow!("configure trial gateway"))?;
    tokio::spawn(company::run(db.clone()));
    tokio::spawn(runtime::run(db.clone(), settings));
    let vp = staff[0];
    let owner = TaskService::new(d, Human(human));
    let coordinator = TaskService::new(d, Employee(vp));
    let original = include_str!("../../../dsh-poc/problem.txt").trim();
    let (scene, tail) = original.split_once('“').expect("math opening quote");
    let (math, tail) = tail.split_once('”').expect("math closing quote");
    let (result, file) = tail.split_once("请把").expect("file requirement");
    let (file, explain) = file.split_once("。").expect("answer requirement");
    let fragments = [
        ("scene", scene.trim()),
        ("math", math),
        ("result", result.trim()),
        ("file", file),
        ("explain", explain),
    ]
    .into_iter()
    .map(|(key, text)| Fragment {
        key: key.into(),
        text: text.into(),
    })
    .collect();
    let source = Source::initial();
    d.publish_requirement(
        Human(human),
        source.clone(),
        Requirement {
            content: original.into(),
            fragments,
        },
    )
    .await?;
    let brief = |source, keys: &[&str], output: &str| {
        Some(TaskBrief {
            source,
            refs: keys.iter().map(|s| s.to_string()).collect(),
            outputs: vec![output.into()],
            checks: vec![],
            spec_refs: vec![],
        })
    };
    let goal = "制作一张带有数学答案气泡的 SVG 插画";
    let interface="算法交付整数和证明，美术交付含可替换 answer 字段的 SVG，总办合成。请提出部门职责、接口与交付顺序建议，不讨论具体题目或画法。";
    let task = owner
        .propose_brief(
            None,
            Proposal {
                parent: None,
                candidate: vp,
                objective: goal.into(),
                criteria: "插画及数值分别验收，再整合".into(),
                dependencies: vec![],
            },
            brief(
                Some(source),
                &["scene", "math", "result", "file", "explain"],
                "result.svg 和答案说明",
            ),
        )
        .await?;
    coordinator.change(task.id, 1, Accept).await?;
    let minutes = if live {
        "算法交付整数，美术独立画图，验收后仅交接整数。".to_owned()
    } else {
        let meeting = Work::Meeting {
            topic: original,
            interface,
        };
        let (a, b) = tokio::try_join!(
            decide(d, staff[1], meeting, "算法部提议"),
            decide(d, staff[2], meeting, "美术部提议")
        )?;
        let combined = format!("{interface} 算法部提议：{a} 美术部提议：{b}。汇总交接约定。");
        decide(
            d,
            vp,
            Work::Meeting {
                topic: original,
                interface: &combined,
            },
            "总办会议纪要",
        )
        .await?
    };
    coordinator
        .change(task.id, 2, RecordKickoff(minutes))
        .await?;
    // The fixture supplies separate briefs, not a transcript or a suggested solution.
    let briefs = [
        (
            "独立求解并说明理由",
            "最少数量及其证明",
            &["math", "explain"][..],
            "answer",
        ),
        (
            "创作精细 SVG 插画",
            "画面符合原始描述，鹈鹕气泡预留整数位置，供总办填入",
            &["scene", "result", "file"][..],
            "result.svg",
        ),
    ];
    let mut plans: Vec<ai_company_domain::identity::TaskId> = vec![];
    for (i, (objective, criteria, keys, output)) in briefs.iter().enumerate() {
        let person = staff[i + 1];
        let sub = coordinator
            .propose_brief(
                None,
                Proposal {
                    parent: Some(task.id),
                    candidate: person,
                    objective: objective.to_string(),
                    criteria: criteria.to_string(),
                    dependencies: vec![],
                },
                brief(None, keys, output),
            )
            .await?;
        if i == 1 && live {
            d.bind_input(
                Employee(vp),
                sub.id,
                Binding {
                    expected: 1,
                    source: plans[0].into_uuid(),
                    output: "answer".into(),
                    input: "speech_number".into(),
                    kind: "integer".into(),
                    required_at: "integrate".into(),
                },
            )
            .await?;
        }
        let svc = TaskService::new(d, Employee(person));
        svc.change(sub.id, if i == 1 && live { 2 } else { 1 }, Accept)
            .await?;
        plans.push(sub.id);
    }
    if live {
        let mut workers = vec![];
        for (i, leader) in staff[1..].iter().enumerate() {
            let dept = departments[i + 1];
            let title = if i == 0 {
                "算法专员"
            } else {
                "美术专员"
            };
            let role = org.create_position(title, vec![]).await?;
            let (_, emp) = org
                .hire(
                    EmployeeProfile {
                        name: title.into(),
                        biography: String::new(),
                        personality: String::new(),
                    },
                    Assignment {
                        department_id: dept,
                        position_id: role.id,
                        manager_id: Some(*leader),
                    },
                )
                .await?;
            let worker = emp.snapshot().id;
            let manager = TaskService::new(d, Employee(*leader));
            manager
                .change(
                    plans[i],
                    2 + i as i32,
                    RecordKickoff("独立执行并自检".into()),
                )
                .await?;
            let (goal, criteria, refs, output) = briefs[i];
            let format = if i == 0 {
                "首行用 ANSWER=整数，随后简述证明。"
            } else {
                "直接返回完整 SVG 源码，气泡内用 __ANSWER__ 表示待填整数。"
            };
            let sub = manager
                .propose_brief(
                    None,
                    Proposal {
                        parent: Some(plans[i]),
                        candidate: worker,
                        objective: goal.into(),
                        criteria: format!("{criteria}。{format}"),
                        dependencies: vec![],
                    },
                    brief(None, refs, output),
                )
                .await?;
            TaskService::new(d, Employee(worker))
                .change(sub.id, 1, Accept)
                .await?;
            workers.push((worker, sub.id));
        }
        let (proof, drawing) = tokio::try_join!(
            decide(d, workers[0].0, Work::Execute(workers[0].1), "math"),
            decide(d, workers[1].0, Work::Execute(workers[1].1), "art")
        )?;
        let number: i64 = proof
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .strip_prefix("ANSWER=")
            .ok_or_else(|| anyhow::anyhow!("missing answer"))?
            .trim()
            .parse()?;
        ensure!(
            number == 21
                && drawing.contains("__ANSWER__")
                && drawing.contains("<svg")
                && drawing.contains("</svg>")
        );
        for (i, (worker, id)) in workers.iter().enumerate() {
            let summary = if i == 0 {
                proof.clone()
            } else {
                "独立画稿".into()
            };
            let outputs = if i == 0 {
                [("answer".into(), json!(number))]
            } else {
                [("result.svg".into(), json!(drawing))]
            };
            TaskService::new(d, Employee(*worker))
                .submit(*id, 2, summary, outputs.into())
                .await?;
            TaskService::new(d, Employee(staff[i + 1]))
                .change(*id, 3, Approve(None))
                .await?;
        }
        ensure!(d
            .task_inputs(staff[2], plans[1], "integrate")
            .await
            .is_err());
        TaskService::new(d, Employee(staff[1]))
            .submit(
                plans[0],
                3,
                proof,
                [("answer".into(), json!(number))].into(),
            )
            .await?;
        coordinator.change(plans[0], 4, Approve(None)).await?;
        let input = d.task_inputs(staff[2], plans[1], "integrate").await?;
        ensure!(input == json!({"speech_number":number}));
        let svg = &drawing[drawing.find("<svg").unwrap()..drawing.rfind("</svg>").unwrap() + 6];
        let result = svg.replace("__ANSWER__", &input["speech_number"].to_string());
        TaskService::new(d, Employee(staff[2]))
            .submit(
                plans[1],
                4,
                "插画".into(),
                [("result.svg".into(), json!(result))].into(),
            )
            .await?;
        coordinator.change(plans[1], 5, Approve(None)).await?;
        println!("{}", json!({"handoff":input,"bytes":result.len()}));
        return Ok(());
    }
    // No staff yet. Request staffing plans without inventing internal meetings.
    tokio::try_join!(
        decide(d, staff[1], Work::Plan(plans[0]), "算法部用人方案"),
        decide(d, staff[2], Work::Plan(plans[1]), "美术部用人方案")
    )?;
    println!(
        "{}",
        json!({"label":"状态","progress":"用人方案已保存，等待人员安排。待招岗位已记录为用人需求，尚未启动执行。"})
    );
    Ok(())
}
