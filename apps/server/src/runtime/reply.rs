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
            .ok_or("请核对可选的协作操作、接收人和必填字段，协作请求不能附带成果。");
    }
    if job.purpose == "review" && action == Some("approve") && fields.len() == 1 {
        return Ok((Outcome::Done, value.to_string()));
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
        ("execute", Some("block"))
        | ("review", Some("approve" | "return"))
        | ("unblock", Some("resolve"))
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
