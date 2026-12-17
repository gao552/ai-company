//! 演示内容只存在于 CLI，不作为组织内核的默认配置。
use ai_company_application::{
    organization::{Assignment, EmployeeProfile},
    request::RequestStore,
};
use ai_company_domain::{DepartmentId, EmploymentId};
use ai_company_persistence::{Database, PgOrganization};
use anyhow::Result;

type Demo = RequestStore<PgOrganization<'static>>;

async fn hire(
    scope: &Demo,
    department_id: DepartmentId,
    manager_id: Option<EmploymentId>,
    person: (&str, &str, &str, &str, &str),
) -> Result<EmploymentId> {
    let (name, title, role, background, personality) = person;
    let svc = scope.service();
    let position = svc.create_position(title, vec![role.into()]).await?;
    let (_, employment) = svc
        .hire(
            EmployeeProfile {
                name: name.into(),
                biography: background.into(),
                personality: personality.into(),
            },
            Assignment {
                department_id,
                position_id: position.id,
                manager_id,
            },
        )
        .await?;
    Ok(employment.snapshot().id)
}

pub async fn seed(db: &Database) -> Result<()> {
    let Some((scope, token)) = db.begin_demo().await? else {
        eprintln!("数据库已有公司，跳过初始化，不更改数据或令牌。");
        return Ok(());
    };
    let svc = scope.service();
    let (_, root) = svc
        .initialize("星辰科技", "AI 软件研发示例公司", "管理层")
        .await?;
    let boss = hire(
        &scope,
        root.id,
        None,
        (
            "林远",
            "CEO",
            "制定经营目标并协调部门",
            "曾负责多个软件产品的交付",
            "冷静务实",
        ),
    )
    .await?;
    svc.set_department_leader(root.id, root.version, Some(boss))
        .await?;
    let teams = [
        (
            "研发部",
            "平台开发与技术验证",
            vec![
                (
                    "沈川",
                    "研发总监",
                    "负责技术方案和研发交付",
                    "有分布式平台架构经验",
                    "严谨果断",
                ),
                (
                    "陈晨",
                    "前端工程师",
                    "开发管理界面",
                    "擅长交互与组件设计",
                    "细致耐心",
                ),
                (
                    "李华",
                    "后端工程师",
                    "实现服务和数据存储",
                    "长期负责数据库开发",
                    "重视可靠性",
                ),
                (
                    "王强",
                    "算法工程师",
                    "设计和评估算法",
                    "有机器学习实验经验",
                    "喜欢探索",
                ),
            ],
        ),
        (
            "产品部",
            "规划产品与用户体验",
            vec![
                (
                    "许衡",
                    "产品总监",
                    "确定产品路线",
                    "主导过企业软件规划",
                    "善于倾听",
                ),
                (
                    "张悦",
                    "产品经理",
                    "梳理需求并组织验收",
                    "做过用户调研",
                    "积极主动",
                ),
            ],
        ),
        (
            "美术部",
            "维护视觉风格和美术资产",
            vec![
                (
                    "苏宁",
                    "美术总监",
                    "制定视觉规范",
                    "曾参与品牌设计",
                    "追求一致性",
                ),
                (
                    "刘欣",
                    "原画师",
                    "绘制角色和场景",
                    "有数字绘画经验",
                    "想象力丰富",
                ),
            ],
        ),
        (
            "质量部",
            "测试与发布质量管理",
            vec![
                (
                    "周明",
                    "测试总监",
                    "制定质量策略",
                    "曾管理自动化测试团队",
                    "关注风险",
                ),
                (
                    "赵阳",
                    "测试工程师",
                    "执行回归测试",
                    "擅长分析边界场景",
                    "善于追问",
                ),
            ],
        ),
    ];
    for (name, description, team) in teams {
        let dept = svc.create_department(root.id, name, description).await?;
        let leader = hire(&scope, dept.id, Some(boss), team[0]).await?;
        svc.set_department_leader(dept.id, dept.version, Some(leader))
            .await?;
        for &person in &team[1..] {
            hire(&scope, dept.id, Some(leader), person).await?;
        }
    }
    svc.configure_policy(
        "agent.hired",
        "招聘审批",
        true,
        vec!["所有者确认".into()],
        None,
    )
    .await?;
    svc.configure_policy(
        "employment.reassigned",
        "岗位调整",
        false,
        vec!["确认岗位和上级".into()],
        None,
    )
    .await?;
    svc.validate_reporting().await?;
    scope.commit(None).await?;
    println!("{token}");
    Ok(())
}
