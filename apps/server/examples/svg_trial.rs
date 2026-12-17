#[path = "../src/runtime.rs"]
mod runtime;
use ai_company_application::{
    organization::{Assignment, EmployeeProfile, OrganizationService},
    runtime::{RuntimeStore, Work},
    task::{Proposal, TaskService},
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
    let db = Arc::new(Database::connect(&url, 6).await?);
    db.migrate("migrations").await?;
    let human: HumanId = env::var("TRIAL_HUMAN")?.parse()?;
    let org = OrganizationService::new(db.as_ref(), human);
    let (_, root) = org.initialize("虚拟画室", "", "总办").await?;
    let mut staff = vec![];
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
        staff.push(id);
    }
    let d = db.as_ref();
    let settings =
        runtime::Settings::load()?.ok_or_else(|| anyhow::anyhow!("configure trial gateway"))?;
    tokio::spawn(runtime::run(db.clone(), settings));
    let vp = staff[0];
    let owner = TaskService::new(d, Human(human));
    let coordinator = TaskService::new(d, Employee(vp));
    let goal = "制作一张带有数学答案气泡的 SVG 插画";
    let interface="算法交付整数和证明，美术交付含可替换 answer 字段的 SVG，总办合成。请提出部门职责、接口与交付顺序建议，不讨论具体题目或画法。";
    let task = owner
        .propose(Proposal {
            parent: None,
            candidate: vp,
            objective: goal.into(),
            criteria: "插画及数值分别验收，再整合".into(),
            dependencies: vec![],
        })
        .await?;
    coordinator.change(task.id, 1, Accept).await?;
    let meeting = Work::Meeting {
        topic: goal,
        interface,
    };
    let (a, b) = tokio::try_join!(
        decide(d, staff[1], meeting, "算法部提议"),
        decide(d, staff[2], meeting, "美术部提议")
    )?;
    let combined = format!("{interface} 算法部提议：{a} 美术部提议：{b}。汇总交接约定。");
    let minutes = decide(
        d,
        vp,
        Work::Meeting {
            topic: goal,
            interface: &combined,
        },
        "总办会议纪要",
    )
    .await?;
    coordinator
        .change(task.id, 2, RecordKickoff(minutes))
        .await?;
    // The fixture supplies separate briefs, not a transcript or a suggested solution.
    let briefs=[
        ("苹果、桃子、西瓜的圆糖分别为7、9、8颗，星糖为7、6、4颗。求保证摸出异形苹果与桃子各一颗的最少数量。","交付整数及最坏情形证明"),
        ("精细静态 SVG：孙悟空驾驶大型客机，鹈鹕在机翼上骑自行车，双翼托北极熊，秦始皇骑熊打螺丝。","交付可编辑图层，鹈鹕气泡留空并标记 id=answer")];
    let mut plans = vec![];
    for (i, (objective, criteria)) in briefs.iter().enumerate() {
        let person = staff[i + 1];
        let sub = coordinator
            .propose(Proposal {
                parent: Some(task.id),
                candidate: person,
                objective: objective.to_string(),
                criteria: criteria.to_string(),
                dependencies: vec![],
            })
            .await?;
        let svc = TaskService::new(d, Employee(person));
        svc.change(sub.id, 1, Accept).await?;
        plans.push(sub.id);
    }
    // No staff yet. Request staffing plans without inventing internal meetings.
    tokio::try_join!(
        decide(d, staff[1], Work::Plan(plans[0]), "算法部用人方案"),
        decide(d, staff[2], Work::Plan(plans[1]), "美术部用人方案")
    )?;
    println!(
        "{}",
        json!({"label":"状态","progress":"用人方案已保存，等待人员安排。尚未提交正式招聘审批或启动执行。"})
    );
    Ok(())
}
