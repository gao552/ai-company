//! A planner can resubmit only the work packages they choose to change.
//! Always re-run full validation on the reconstructed proposal.
use super::*;

fn scope(session: &RuntimeSession, job: &Job) -> Option<String> {
    let thread = session.external_session_id.as_deref()?;
    let key = (
        &session.execution_epoch,
        thread,
        job.id,
        job.employment.to_string(),
        &job.prompt,
        &job.coordination,
    );
    Some(prompt_digest(&serde_json::to_string(&key).ok()?))
}

pub(super) fn remember(session: &mut RuntimeSession, job: &Job, step: &Step, text: &str) {
    if job.purpose != "plan"
        || step.outcome != Outcome::Continue
        || !step.progress.starts_with("分工方案未通过校验。")
        || text.len() > 256 * 1024
    {
        return;
    }
    let Some(key) = scope(session, job) else {
        return;
    };
    let Ok(Value::Object(mut plan)) = serde_json::from_str(text) else {
        return;
    };
    // Never implicitly carry forward an action, schedule or follow-up.
    if plan.len() != 1 {
        return;
    }
    if let Some(Value::Array(parts)) = plan.remove("packages") {
        if parts.len() > 1 && parts.iter().all(Value::is_object) {
            session.plan_draft = Some(json!({"key":key,"next":job.steps+1,"parts":parts}));
        }
    }
}

pub(super) struct Draft {
    thread: String,
    parts: Vec<Value>,
}

pub(super) fn take(session: &mut RuntimeSession, job: &Job, follow: &mut String) -> Option<Draft> {
    let mut draft = session.plan_draft.take()?;
    if job.purpose != "plan"
        || !job.progress.starts_with("分工方案未通过校验。")
        || draft["next"] != job.steps
        || draft["key"] != scope(session, job)?
    {
        return None;
    }
    let Value::Array(parts) = draft["parts"].take() else {
        return None;
    };
    let thread = session.external_session_id.clone()?;
    follow.push_str(&format!(r#"
上次的 {} 个工作包未通过校验。你可完整重提，也可返回 {{"replace_packages":[{{"index":0,"package":{{...}}}}]}}，仅替换指定索引的完整工作包，其余沿用本人上次草案。索引从 0 开始，整份方案仍会重新校验。"#,parts.len()));
    let malformed: Vec<_> = parts
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            serde_json::from_value::<ai_company_application::runtime::Package>(item.clone())
                .is_err()
                .then_some(index)
        })
        .take(12)
        .collect();
    if !malformed.is_empty() {
        follow.push_str(&format!(" 结构不符合约定的工作包包括 {malformed:?}。"));
    }
    Some(Draft { thread, parts })
}

pub(super) fn expand(draft: Option<Draft>, session: &RuntimeSession, raw: String) -> String {
    let Some(mut draft) = draft else { return raw };
    if session.external_session_id.as_ref() != Some(&draft.thread) {
        return raw;
    }
    let Ok(Value::Object(mut response)) = serde_json::from_str(&raw) else {
        return raw;
    };
    if response.len() != 1 {
        return raw;
    }
    let Some(Value::Array(changes)) = response.remove("replace_packages") else {
        return raw;
    };
    if changes.is_empty() || changes.len() > draft.parts.len() {
        return raw;
    }
    let mut indices = std::collections::HashSet::new();
    for change in changes {
        let Value::Object(mut change) = change else {
            return raw;
        };
        if change.len() != 2 {
            return raw;
        }
        let Some(i) = change
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
        else {
            return raw;
        };
        let Some(replacement @ Value::Object(_)) = change.remove("package") else {
            return raw;
        };
        if i >= draft.parts.len() || !indices.insert(i) {
            return raw;
        }
        draft.parts[i] = replacement;
    }
    json!({"packages":draft.parts}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_company_domain::EmploymentId;

    #[test]
    fn only_the_same_planner_can_repair_their_last_attempt_and_all_packages_are_rechecked() {
        let report = EmploymentId::generate().into_uuid();
        let mut job = Job {
            purpose: "plan".into(),
            id: report,
            employment: EmploymentId::generate(),
            prompt: json!({"direct_reports":[{"id":report}]}).to_string(),
            coordination: None,
            images: vec![],
            name: String::new(),
            position: String::new(),
            progress: String::new(),
            steps: 0,
        };
        let mut session = RuntimeSession {
            external_session_id: Some("original".into()),
            ..Default::default()
        };
        let package = json!({"owner":{"report":report},"objective":"A","criteria":"verify"});
        let first = json!({"packages":[package,{}]}).to_string();
        let step = parse_step_text(&first, 1, 1, &job);
        assert_eq!(step.outcome, Outcome::Continue);
        remember(&mut session, &job, &step, &first);
        job.steps += 1;
        job.progress = step.progress;
        let mut follow = job.progress.clone();
        let draft = take(&mut session.clone(), &job, &mut follow);
        assert!(follow.contains("[1]"));
        let replacement = json!({"index":1,"package":package});
        let patch = json!({"replace_packages":[replacement]}).to_string();
        let mut wrong = session.clone();
        wrong.external_session_id = Some("new".into());
        assert_eq!(expand(draft, &wrong, patch.clone()), patch);
        assert!(take(&mut wrong, &job, &mut String::new()).is_none());
        let attempt = |raw: String| {
            let draft = take(&mut session.clone(), &job, &mut String::new());
            parse_step_text(&expand(draft, &session, raw), 1, 1, &job)
        };
        let valid = attempt(patch);
        assert_eq!(valid.outcome, Outcome::Done);
        let data: Value = serde_json::from_str(&valid.progress).unwrap();
        assert_eq!(data["packages"][0], package);
        assert_eq!(data["packages"][1], package);
        let mut invalid = replacement.clone();
        invalid["package"]["owner"]["report"] = json!(job.employment.to_string());
        for changes in [
            json!([invalid]),
            json!([replacement, replacement]),
            json!([{"index":2,"package":package}]),
        ] {
            assert_eq!(
                attempt(json!({"replace_packages":changes}).to_string()).outcome,
                Outcome::Failed
            );
        }
        job.coordination = Some(json!({"changed":true}));
        assert!(take(&mut session, &job, &mut follow).is_none());
        assert!(session.plan_draft.is_none());
    }
}
