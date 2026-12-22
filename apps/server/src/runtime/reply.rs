//! Interpret a single response before capturing files or starting self-review.
//! Authorization and business transitions remain in the application and store.
use super::*;
use ai_company_application::action;

pub(super) fn applies(job: &Job) -> bool {
    matches!(
        job.purpose.as_str(),
        "execute" | "integrate" | "review" | "unblock"
    ) && delivery_keys(job).is_some()
}

const INVALID: &str = "工作回复未识别。";

pub(super) fn can_reuse(job: &Job) -> bool {
    job.purpose == "review"
        && serde_json::from_str::<Value>(&job.prompt).is_ok_and(|v| v["reuse"].is_object())
}

/// Plans and free-text tasks can also use standalone coordination commands.
/// Never let a malformed command pass through as a public text deliverable.
pub(super) fn coordination_step(
    job: &Job,
    text: &str,
    input_tokens: i64,
    output_tokens: i64,
) -> Option<Step> {
    let request = text.contains("\"action\"")
        && action::STANDALONE_ACTIONS
            .iter()
            .any(|name| text.contains(name));
    let note = text.contains("\"note\"") && text.contains("\"employee\"");
    if !request && !note {
        return None;
    }
    if let Some(value) = dsh::tool_request::decode(text) {
        let request = value["action"]
            .as_str()
            .is_some_and(|name| action::STANDALONE_ACTIONS.contains(&name));
        let note = value.get("note").is_some() && value.get("employee").is_some();
        if !request && !note {
            // Mentioning a command in an ordinary plan or message is harmless.
            return None;
        }
    }
    Some(parse(job, text, input_tokens, output_tokens))
}

pub(super) fn parse(job: &Job, text: &str, input_tokens: i64, output_tokens: i64) -> Step {
    let (outcome, progress) = classify(job, text).unwrap_or_else(|reason| {
        let outcome = if job.progress.starts_with(INVALID) {
            Outcome::Failed
        } else {
            Outcome::Continue
        };
        (
            outcome,
            format!("{INVALID}{reason}请只重述这次决定，无需重做已完成的操作。"),
        )
    });
    Step {
        outcome,
        progress,
        input_tokens,
        output_tokens,
    }
}

fn classify(job: &Job, text: &str) -> Result<(Outcome, String), &'static str> {
    let value = dsh::tool_request::decode(text)
        .ok_or("请只返回一个完整 JSON 对象，不要混合工具请求、协作和交付。")?;
    let fields = value.as_object().ok_or("需要一个对象。")?;
    let action = match fields.get("action") {
        Some(v) => Some(v.as_str().ok_or("action 应为字符串。")?),
        None => None,
    };
    if action == Some("tool") {
        return Err("工具请求未执行。请使用当前环境提供的工具，协作操作应单独返回。");
    }
    if action.is_some() && action::is_coordination(job, &value.to_string()) {
        return action::decision(job, &value.to_string())
            .ok_or("请核对可选的协作操作、对象和必填字段，协作请求不能混入正式交付或验收。");
    }
    if job.purpose == "review" && action == Some("approve") {
        if fields.contains_key("reuse")
            && (!can_reuse(job) || !matches_kind(&value["reuse"], "text"))
        {
            return Err("仅在提供原样转交选项时可用 reuse 填写完整汇总。");
        }
        if fields
            .keys()
            .all(|k| matches!(k.as_str(), "action" | "progress" | "reuse"))
            && (!fields.contains_key("progress") || matches_kind(&value["progress"], "text"))
        {
            return Ok((Outcome::Done, value.to_string()));
        }
    }
    let progress = value["progress"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
        .ok_or("请在 progress 中填写具体进度或依据。")?;
    let hold = policy_for(job).is_some()
        && matches!(
            (job.purpose.as_str(), action),
            ("execute", Some("block")) | ("integrate" | "unblock", Some("wait"))
        );
    let simple = fields.keys().all(|k| {
        matches!(k.as_str(), "action" | "progress")
            || (hold && matches!(k.as_str(), "cause" | "rule"))
    });
    if hold && simple && action == Some("wait") {
        let basis = ai_company_application::project::hold_basis(
            policy_for(job).unwrap(),
            value["cause"].as_str(),
            value["rule"].as_str().unwrap_or_default(),
        )
        .ok_or(HOLD_GUIDE)?;
        return Ok((Outcome::Wait, format!("{basis} {progress}")));
    }
    match (job.purpose.as_str(), action) {
        ("execute" | "integrate", Some("continue")) if simple => {
            Ok((Outcome::Continue, progress.to_owned()))
        }
        ("integrate" | "unblock", Some("wait")) if simple => {
            Ok((Outcome::Wait, progress.to_owned()))
        }
        ("execute", Some("block")) | ("review", Some("return")) | ("unblock", Some("resolve"))
            if simple =>
        {
            Ok((Outcome::Done, value.to_string()))
        }
        ("execute", None | Some("done")) | ("integrate", Some("done")) => {
            if !value["outputs"].is_object()
                || fields.keys().any(|k| {
                    !matches!(
                        k.as_str(),
                        "action" | "progress" | "outputs" | "verification"
                    )
                })
            {
                return Err(
                    "正式交付需单独提供 progress 和 outputs 对象。只记录进度请使用 continue。",
                );
            }
            Ok((Outcome::Done, value.to_string()))
        }
        _ => Err("操作与当前步骤不符或混入其他字段。请核对可选操作。"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_company_domain::EmploymentId;

    #[test]
    fn only_the_offered_review_can_authorize_reuse_of_unchanged_results() {
        let mut job = job();
        job.purpose = "review".into();
        let approval = r#"{"action":"approve","progress":"验收通过","reuse":"结论与依据"}"#;
        assert_eq!(parse(&job, approval, 0, 0).outcome, Outcome::Continue);
        job.prompt =
            json!({"delivery_keys":["report"],"reuse":{"sources":{"report":{}}}}).to_string();
        assert_eq!(parse(&job, approval, 0, 0).outcome, Outcome::Done);
        for invalid in [
            r#"{"action":"approve","reuse":" "}"#,
            r#"{"action":"approve","reuse":{"report":"另一份正文"}}"#,
            r#"{"action":"approve","reuse":"结论","outputs":{"report":"替换正文"}}"#,
            r#"{"action":"return","progress":"需修改","reuse":"结论"}"#,
        ] {
            assert_eq!(parse(&job, invalid, 0, 0).outcome, Outcome::Continue);
        }
    }

    fn job() -> Job {
        let employee = EmploymentId::generate();
        Job {
            images: vec![],
            coordination: Some(json!({"project":{}})),
            id: employee.into_uuid(),
            employment: employee,
            name: String::new(),
            position: String::new(),
            purpose: "execute".into(),
            prompt: json!({"delivery_keys":["report"],"work_prompt":"整理报告"}).to_string(),
            progress: String::new(),
            steps: 6,
        }
    }

    #[test]
    fn planner_sees_one_page_and_can_assign_across_pages() {
        let settings = Settings {
            execution_epoch: None,
            endpoint: None,
            model: String::new(),
            key: None,
            effort: None,
            thinking: None,
            harness: None,
            slots: 1,
            slice: Duration::from_secs(1),
            timeout: Duration::from_secs(1),
        };
        let mut job = job();
        job.purpose = "plan".into();
        let roster = (0..50)
            .map(|i| {
                json!({
                    "id":uuid::Uuid::new_v4(), "name":format!("成员{i:02}")
                })
            })
            .collect::<Vec<_>>();
        job.prompt = json!({"direct_reports":roster,"objective":"建筑建模"}).to_string();
        job.coordination = Some(json!({"colleagues":roster,"project":{
            "members":roster.iter().map(|p| &p["id"]).collect::<Vec<_>>()
        }}));
        job.attach_team(json!({"offset":6,"total":50,"members":&roster[6..12]}));
        let (system, user) = settings.prompts(&job).unwrap();
        assert!(system.contains("recall_team"));
        assert!(user.contains("成员06"));
        assert!(!user.contains("成员49"));
        assert!(!user.contains(roster[49]["id"].as_str().unwrap()));
        let assign = |id: &Value| {
            let plan = json!({"packages":[{
                "owner":{"report":id},"objective":"建模","criteria":"外观完整"
            }]});
            super::super::parse_step_text(&plan.to_string(), 0, 0, &job).outcome
        };
        assert_eq!(assign(&roster[49]["id"]), Outcome::Done);
        assert_ne!(assign(&json!(uuid::Uuid::new_v4())), Outcome::Done);
    }

    #[test]
    fn introductions_are_personal_and_team_actions_are_scoped_and_optional() {
        let mut job = job();
        let employee = uuid::Uuid::new_v4();
        let intro = json!({"action":"update_introduction","expected":0,
            "introduction":"擅长 Blender 建模","progress":"整理工作信息"});
        let recall = json!({"action":"recall_team","progress":"确认分工"});
        let note = json!({"action":"remember_colleague","employee":employee,
            "expected":0,"note":"私有经验","progress":"确认分工"});
        let decide = |j: &Job, v: &Value| action::decision(j, &v.to_string()).map(|d| d.0);

        assert_eq!(decide(&job, &intro), Some(Outcome::Coordinate));
        assert_eq!(decide(&job, &note), None);
        assert_eq!(decide(&job, &recall), None);
        job.coordination = Some(json!({"team":{"members":[]}}));
        for purpose in ["agenda", "meeting", "kickoff"] {
            job.purpose = purpose.into();
            assert!(action::people_guide(&action::available(&job)).is_empty());
            for v in [&intro, &recall, &note] {
                assert_eq!(decide(&job, v), None);
            }
        }
        for purpose in ["plan", "review", "unblock", "integrate"] {
            job.purpose = purpose.into();
            for v in [&intro, &recall, &note] {
                let step = super::super::parse_step_text(&v.to_string(), 4, 7, &job);
                assert_eq!(step.outcome, Outcome::Coordinate);
                assert_eq!(step.progress, v.to_string());
            }
        }
        job.purpose = "review".into();
        for (base, key, value) in [
            (&intro, "employee", json!(employee)),
            (&intro, "introduction", json!("字".repeat(321))),
            (&recall, "query", json!("字".repeat(121))),
            (&recall, "offset", json!(-1)),
            (&note, "employee", json!(job.employment.into_uuid())),
            (&note, "expected", json!(-1)),
            (&note, "note", json!("字".repeat(481))),
            (&note, "progress", json!("  ")),
            (&note, "outputs", json!({})),
        ] {
            let mut v = base.clone();
            v[key] = value;
            assert_eq!(decide(&job, &v), None);
        }
        assert_eq!(
            parse(&job, r#"{"action":"approve"}"#, 0, 0).outcome,
            Outcome::Done
        );
        job.coordination = Some(json!({}));
        assert_eq!(decide(&job, &note), None);
        assert_eq!(decide(&job, &recall), None);
    }

    #[test]
    fn private_actions_cannot_turn_into_a_public_plan_or_text_delivery() {
        let mut job = job();
        job.purpose = "plan".into();
        job.coordination = Some(json!({"team":{"members":[]}}));
        let tagged = r#"<｜DSML｜ calls>
<｜DSML｜ invoke name="tool">
<｜DSML｜ parameter name="action" string="true">recall_team</｜DSML｜ parameter>
<｜DSML｜ parameter name="query" string="true">Blender</｜DSML｜ parameter>
<｜DSML｜ parameter name="offset" string="false">6</｜DSML｜ parameter>
<｜DSML｜ parameter name="progress" string="true">确认分工</｜DSML｜ parameter>
</｜DSML｜ invoke>
</｜DSML｜ calls>"#;
        let step = super::super::parse_step_text(tagged, 4, 7, &job);
        assert_eq!(step.outcome, Outcome::Coordinate);
        assert_eq!(
            serde_json::from_str::<Value>(&step.progress).unwrap()["offset"],
            6
        );
        job.purpose = "execute".into();
        job.prompt = json!({"work_prompt":"整理报告"}).to_string();
        for bad in [
            r#"{"action":"remember_colleague","note":"私有经验""#,
            r#"{"action":"done","note":"私有经验","employee":"A","progress":"完成"}"#,
            r#"{"action":"recall_team","query":"私有经验","progress":"确认分工"}"#,
        ] {
            let step = super::super::parse_step_text(bad, 4, 7, &job);
            assert_eq!(step.outcome, Outcome::Continue);
            assert!(!step.progress.contains("私有经验"));
        }
        assert!(
            coordination_step(&job, r#"{"action":"message","body":"recall_team"}"#, 0, 0).is_none()
        );
    }

    #[test]
    fn sharing_a_partial_snapshot_is_optional_and_never_submits_work() {
        let mut job = job();
        let ask = json!({"action":"request_inspection","outputs":{"report":"草案"},
            "question":"叙事清楚吗？","progress":"继续制作"});
        let mut show = json!({"action":"show_progress","outputs":{"report":1},"progress":"初稿"});
        let decide = |j: &Job, v: &Value| action::decision(j, &v.to_string()).map(|v| v.0);
        assert!(decide(&job, &ask).is_none());
        job.coordination = Some(json!({"inspection":{"can_share":true}}));
        job.prompt = json!({"delivery_keys":["report","appendix"]}).to_string();
        for purpose in ["plan", "review", "agenda", "execute", "integrate"] {
            job.purpose = purpose.into();
            for cmd in [&ask, &show] {
                assert_eq!(
                    decide(&job, cmd),
                    matches!(purpose, "execute" | "integrate").then_some(Outcome::Coordinate)
                );
            }
        }
        assert!(action::inspection_guide(&job).contains("request_inspection"));
        for value in [
            json!({"workspace":"draft"}),
            json!({"file":"draft/test.txt"}),
            json!({"ref_type":"git_ref","commit":"a".repeat(40)}),
        ] {
            show["outputs"]["report"] = value;
            assert_eq!(decide(&job, &show), Some(Outcome::Coordinate));
        }
        for (key, value) in [
            ("outputs", json!({})),
            ("outputs", json!({"report":true})),
            ("outputs", json!({"report":"草案","other":1})),
            ("outputs", json!({"report":{"workspace":"../secret"}})),
            (
                "outputs",
                json!({"report":{"file":"draft","workspace":"."}}),
            ),
            ("outputs", json!({"report":{"ref_type":"artifact"}})),
            ("question", json!("字".repeat(501))),
            ("progress", json!(" ")),
            ("verification", json!({})),
        ] {
            let mut invalid = ask.clone();
            invalid[key] = value;
            assert!(decide(&job, &invalid).is_none());
            assert_eq!(
                parse(&job, &invalid.to_string(), 0, 0).outcome,
                Outcome::Continue
            );
        }
        job.prompt = "{}".into();
        assert!(decide(&job, &show).is_none());
        assert_eq!(
            coordination_step(&job, &ask.to_string(), 0, 0)
                .unwrap()
                .outcome,
            Outcome::Continue
        );
    }

    #[test]
    fn inspection_is_scoped_to_children_and_feedback_to_the_viewed_snapshot() {
        let mut job = job();
        let child = uuid::Uuid::new_v4();
        let snapshot = uuid::Uuid::new_v4();
        let inspect = json!({"action":"inspect_work","task_id":child,"progress":"检查"});
        let feedback = json!({"action":"inspection_feedback","snapshot":snapshot,
            "feedback":"请核对第一段","progress":"已查看"});
        let decide = |j: &Job, v: &Value| action::decision(j, &v.to_string()).map(|v| v.0);
        job.purpose = "review".into();
        assert!(decide(&job, &inspect).is_none());
        job.coordination = Some(json!({"inspection":{"children":[{"task_id":child}]}}));
        assert_eq!(decide(&job, &inspect), Some(Outcome::Coordinate));
        assert!(decide(&job, &feedback).is_none());
        job.coordination = Some(json!({"inspection":{"reminder":true,
            "children":[{"task_id":child}],"current":{"snapshot":snapshot}}}));
        assert_eq!(decide(&job, &feedback), Some(Outcome::Coordinate));
        for (cmd, key, value) in [
            (&inspect, "task_id", json!(job.id)),
            (&inspect, "snapshot", json!(uuid::Uuid::nil())),
            (&feedback, "snapshot", json!(job.id)),
            (&feedback, "feedback", json!("字".repeat(2001))),
            (&feedback, "feedback", json!(" ")),
            (&feedback, "outputs", json!({})),
        ] {
            let mut invalid = cmd.clone();
            invalid[key] = value;
            assert!(decide(&job, &invalid).is_none());
        }
        for action in ["approve", "return"] {
            let mut mixed = feedback.clone();
            mixed["action"] = json!(action);
            assert_eq!(
                parse(&job, &mixed.to_string(), 0, 0).outcome,
                Outcome::Continue
            );
        }
        job.purpose = "agenda".into();
        assert!(action::inspection_guide(&job).contains("done"));
        assert_eq!(decide(&job, &json!({"action":"done"})), Some(Outcome::Done));
        assert_eq!(decide(&job, &feedback), Some(Outcome::Coordinate));
        for source in ["research", "support", "project_invitation", "consultation"] {
            job.prompt = json!({"source":source}).to_string();
            assert!(action::inspection_guide(&job).is_empty());
            assert!(decide(&job, &inspect).is_none());
            assert!(decide(&job, &feedback).is_none());
        }
    }

    #[test]
    fn json_and_dsml_inspection_requests_stay_separate_from_acceptance() {
        let mut job = job();
        let task = uuid::Uuid::new_v4();
        let version = uuid::Uuid::new_v4();
        job.coordination = Some(json!({"inspection":{"can_share":true,
            "children":[{"task_id":task}],"current":{"snapshot":version}}}));
        for (purpose, cmd) in [
            (
                "execute",
                json!({"action":"show_progress","outputs":{"report":"草稿"},"progress":"继续"}),
            ),
            (
                "integrate",
                json!({"action":"request_inspection","outputs":{"report":2},"progress":"继续"}),
            ),
            (
                "agenda",
                json!({"action":"inspect_work","task_id":task,"snapshot":version,"progress":"核对"}),
            ),
            (
                "review",
                json!({"action":"inspection_feedback","snapshot":version,"feedback":"意见","progress":"已查看"}),
            ),
        ] {
            job.purpose = purpose.into();
            let args: String = cmd
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| {
                    let kind = v.is_string();
                    let text = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
                    format!(r#"<｜DSML｜ parameter name="{k}" string="{kind}">{text}</｜DSML｜ parameter>"#)
                })
                .collect();
            let tagged = format!(
                r#"<｜DSML｜ calls><｜DSML｜ invoke name="tool">{args}</｜DSML｜ invoke></｜DSML｜ calls>"#
            );
            for text in [cmd.to_string(), tagged] {
                let step = super::super::parse_step_text(&text, 1, 1, &job);
                assert_eq!(step.outcome, Outcome::Coordinate);
                assert_eq!(serde_json::from_str::<Value>(&step.progress).unwrap(), cmd);
            }
        }
    }

    #[test]
    fn input_requests_and_late_forwarding_use_only_the_active_task() {
        let mut job = job();
        let child = uuid::Uuid::new_v4();
        let ask =
            json!({"action":"request_input","request":"需要预演核对口型","progress":"先整理素材"});
        let send = json!({"action":"forward_inputs","task_id":child,
            "inputs":[{"name":"animatic","required_at":"delivery"}],"progress":"核对交接"});
        let decide = |j: &Job, v: &Value| action::decision(j, &v.to_string()).map(|v| v.0);
        assert!(decide(&job, &ask).is_none());
        job.coordination = Some(
            json!({"handoff":{"inputs":[{"name":"animatic","ready":false}],
            "children":[{"task_id":child}],"can_request":true,"reminder":true}}),
        );
        job.prompt = json!({"source":"personal","task_id":job.id}).to_string();
        for purpose in [
            "plan",
            "execute",
            "review",
            "unblock",
            "integrate",
            "agenda",
            "meeting",
            "kickoff",
        ] {
            job.purpose = purpose.into();
            assert_eq!(
                decide(&job, &ask),
                matches!(purpose, "plan" | "execute" | "integrate" | "agenda")
                    .then_some(Outcome::Coordinate)
            );
            assert_eq!(
                decide(&job, &send),
                matches!(purpose, "agenda" | "review" | "unblock" | "integrate")
                    .then_some(Outcome::Coordinate)
            );
        }
        job.purpose = "agenda".into();
        assert!(action::handoff_guide(&job).contains("done"));
        assert_eq!(
            decide(&job, &json!({"action":"done","progress":"留待整合"})),
            Some(Outcome::Done)
        );
        for (command, key, value) in [
            (&ask, "request", json!(" ")),
            (&ask, "request", json!("字".repeat(501))),
            (&ask, "recipient", json!(child)),
            (&send, "task_id", json!(job.id)),
            (&send, "inputs", json!([])),
            (
                &send,
                "inputs",
                json!([{"name":"outside","required_at":"delivery"}]),
            ),
            (
                &send,
                "inputs",
                json!([send["inputs"][0], send["inputs"][0]]),
            ),
        ] {
            let mut invalid = command.clone();
            invalid[key] = value;
            assert!(decide(&job, &invalid).is_none());
        }
        for source in ["research", "support", "project_invitation", "consultation"] {
            job.prompt = json!({"source":source,"task_id":job.id}).to_string();
            assert!(action::handoff_guide(&job).is_empty());
            assert!(decide(&job, &ask).is_none());
            assert!(decide(&job, &send).is_none());
        }
        job.prompt = json!({"source":"personal","task_id":null}).to_string();
        assert!(decide(&job, &ask).is_none());
        assert!(decide(&job, &send).is_none());
    }

    #[test]
    fn input_actions_cannot_become_text_deliveries() {
        let mut job = job();
        let child = uuid::Uuid::new_v4();
        job.coordination = Some(json!({"handoff":{"inputs":[{"name":"timeline"}],
            "children":[{"task_id":child}],"can_request":true}}));
        job.prompt = json!({"work_prompt":"音画同步"}).to_string();
        let ask = r#"<｜DSML｜ calls>
<｜DSML｜ invoke name="tool">
<｜DSML｜ parameter name="action" string="true">request_input</｜DSML｜ parameter>
<｜DSML｜ parameter name="request" string="true">请发时间轴</｜DSML｜ parameter>
<｜DSML｜ parameter name="progress" string="true">整理素材</｜DSML｜ parameter>
</｜DSML｜ invoke>
</｜DSML｜ calls>"#;
        let send = format!(
            r#"<｜DSML｜ calls>
<｜DSML｜ invoke name="tool">
<｜DSML｜ parameter name="action" string="true">forward_inputs</｜DSML｜ parameter>
<｜DSML｜ parameter name="task_id" string="true">{child}</｜DSML｜ parameter>
<｜DSML｜ parameter name="inputs" string="false">[{{"name":"timeline","required_at":"delivery"}}]</｜DSML｜ parameter>
<｜DSML｜ parameter name="progress" string="true">安排交接</｜DSML｜ parameter>
</｜DSML｜ invoke>
</｜DSML｜ calls>"#
        );
        let parse = |j: &Job, t: &str| super::super::parse_step_text(t, 1, 1, j).outcome;
        assert_eq!(parse(&job, ask), Outcome::Coordinate);
        assert_eq!(parse(&job, &send), Outcome::Continue);
        job.purpose = "integrate".into();
        assert_eq!(parse(&job, &send), Outcome::Coordinate);
        assert_eq!(
            parse(&job, &send.replace("timeline", "other")),
            Outcome::Continue
        );
    }

    #[test]
    fn project_goal_is_a_scoped_read_not_a_verdict_or_delivery() {
        let mut job = job();
        let tagged = r#"<｜DSML｜ calls>
<｜DSML｜ invoke name="tool">
<｜DSML｜ parameter name="action" string="true">read_project_goal</｜DSML｜ parameter>
<｜DSML｜ parameter name="source" string="true">original</｜DSML｜ parameter>
<｜DSML｜ parameter name="progress" string="true">核对方向</｜DSML｜ parameter>
</｜DSML｜ invoke>
</｜DSML｜ calls>"#;
        let mut raw =
            json!({"action":"read_project_goal","source":"original","progress":"核对方向"});
        assert_eq!(parse(&job, tagged, 1, 1).outcome, Outcome::Continue);
        job.coordination = Some(json!({"project":{"goal":{"revision":2}}}));
        for purpose in ["review", "unblock", "integrate", "execute"] {
            job.purpose = purpose.into();
            for text in [tagged, &raw.to_string()] {
                let step = super::super::parse_step_text(text, 1, 1, &job);
                assert_eq!(step.outcome, Outcome::Coordinate);
                assert_eq!(step.progress, raw.to_string());
            }
        }
        raw["source"] = json!({"revision":0});
        assert_eq!(
            parse(&job, &raw.to_string(), 0, 0).outcome,
            Outcome::Continue
        );
        raw["source"] = json!("current");
        raw["project"] = json!("unrelated");
        assert_eq!(
            parse(&job, &raw.to_string(), 0, 0).outcome,
            Outcome::Continue
        );
    }

    #[test]
    fn support_requires_the_same_authority_and_payload_in_both_encodings() {
        let mut job = job();
        let recipient = uuid::Uuid::new_v4();
        let tagged = format!(
            r#"<｜DSML｜ calls>
<｜DSML｜ invoke name="tool">
<｜DSML｜ parameter name="action" string="true">request_support</｜DSML｜ parameter>
<｜DSML｜ parameter name="recipients" string="false">["{recipient}"]</｜DSML｜ parameter>
<｜DSML｜ parameter name="topic" string="true">请提供基线版本</｜DSML｜ parameter>
<｜DSML｜ parameter name="minutes" string="false">10</｜DSML｜ parameter>
<｜DSML｜ parameter name="progress" string="true">本人草稿</｜DSML｜ parameter>
</｜DSML｜ invoke>
</｜DSML｜ calls>"#
        );
        let plain = json!({"action":"request_support","recipients":[recipient],
            "minutes":10,"topic":"请提供基线版本","progress":"本人草稿"})
        .to_string();
        for text in [&tagged, &plain] {
            let step = parse(&job, text, 4, 7);
            assert_eq!(step.outcome, Outcome::Coordinate);
            assert_eq!(step.progress, plain);
            assert_eq!((step.input_tokens, step.output_tokens), (4, 7));
            let invalid = text.replace(&recipient.to_string(), &job.employment.to_string());
            let rejected = parse(&job, &invalid, 4, 7);
            assert_eq!(rejected.outcome, Outcome::Continue);
            assert!(!rejected.progress.contains("本人草稿"));
        }
        job.coordination = Some(json!({}));
        assert_eq!(parse(&job, &tagged, 0, 0).outcome, Outcome::Continue);
        job.coordination = None;
        assert_eq!(parse(&job, &plain, 0, 0).outcome, Outcome::Continue);
    }

    #[test]
    fn progress_is_not_a_delivery_and_mixed_actions_are_never_dispatched() {
        let mut job = job();
        let step = parse(
            &job,
            r#"{"action":"continue","progress":"已完成第一部分"}"#,
            1,
            1,
        );
        assert_eq!(step.outcome, Outcome::Continue);
        assert_eq!(step.progress, "已完成第一部分");
        for bad in [
            r#"{"action":"block","progress":"缺少输入","outputs":{}}"#,
            r#"{"action":"tool","tool":"shell","command":"pwd"}"#,
            r#"{"action":"unknown","progress":"完成","outputs":{}}"#,
            r#"{"action":"continue","progress":"暂存","outputs":{}}"#,
            r#"{"action":"done","action":"block","progress":"伪造"}"#,
            r#"{"progress":"只写了进度"}"#,
            r#"{"action":"request_help","progress":"待确认","request":"确认","outputs":{}}"#,
        ] {
            let correction = parse(&job, bad, 1, 1);
            assert_eq!(correction.outcome, Outcome::Continue);
            assert!(correction.progress.starts_with(INVALID));
            job.progress = correction.progress;
            assert_eq!(parse(&job, bad, 1, 1).outcome, Outcome::Failed);
            job.progress.clear();
        }
        assert_eq!(
            parse(&job, r#"{"progress":"完成","outputs":{}}"#, 0, 0).outcome,
            Outcome::Done
        );
        assert_eq!(
            parse(&job, r#"{"action":"block","progress":"缺少输入"}"#, 0, 0).outcome,
            Outcome::Done
        );
        job.purpose = "integrate".into();
        assert_eq!(
            parse(&job, r#"{"action":"wait","progress":"有冲突"}"#, 0, 0).outcome,
            Outcome::Wait
        );
        job.purpose = "review".into();
        assert_eq!(
            parse(&job, r#"{"action":"approve"}"#, 0, 0).outcome,
            Outcome::Done
        );
        assert_ne!(
            parse(&job, r#"{"action":"return"}"#, 0, 0).outcome,
            Outcome::Done
        );
        assert_eq!(
            parse(&job, r#"{"action":"approve","progress":"已复验"}"#, 0, 0).outcome,
            Outcome::Done
        );
        assert_eq!(
            parse(
                &job,
                r#"{"action":"approve","progress":"通过","outputs":{}}"#,
                0,
                0
            )
            .outcome,
            Outcome::Continue
        );
    }
}
