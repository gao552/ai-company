//! Optional live transport check. No business inputs or company database.
use ai_company_harness::{
    codex::CodexRuntime,
    dsh::DshHarness,
    runtime::{
        AgentRuntime, CapabilityTier, InputMount, RuntimeEvent, RuntimeRequest, RuntimeSession,
    },
};
use anyhow::{ensure, Result};
use std::{env, fs, sync::Mutex, time::Duration};

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(
        env::var("AI_COMPANY_EXECUTION_EPOCH").is_ok_and(|x| !x.is_empty()),
        "isolated environment required"
    );
    ensure!(
        env::var_os("DATABASE_URL").is_none(),
        "run without a company database"
    );
    let backend = env::var("RUNTIME_HARNESS").unwrap_or_else(|_| "dsh".into());
    let harness: Box<dyn AgentRuntime> = match backend.as_str() {
        "codex" => Box::new(CodexRuntime::from_env(Duration::from_secs(180))),
        "dsh" => Box::new(DshHarness::from_env(
            &env::var("RUNTIME_MODEL_URL")?,
            env::var("RUNTIME_MODEL")?,
            None,
            Some("high".into()),
            Duration::from_secs(180),
            2,
        )?),
        _ => anyhow::bail!("expected dsh or codex"),
    };
    let report = harness.preflight().await?;
    ensure!(
        report["backend"] == backend
            && report["isolation_enforced"] == true
            && report["native_tools"] == false
            && report["network"] == "none"
            && report["input_read_only"] == true
            && report["review_read_only"] == true
            && report["cross_employee_read_denied"] == true
            && report["cross_employee_write_denied"] == true
    );
    println!("verified {backend} isolation: {report}");
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let input = [InputMount::ProjectFile {
        name: "nonce.txt".to_owned(),
        bytes: nonce.as_bytes().to_vec(),
    }];
    let mut session = RuntimeSession::default();
    let events = Mutex::new(Vec::new());
    let listener = |e| match e {
        RuntimeEvent::ToolCall { tool, .. } => {
            eprintln!("tool {tool}");
            events.lock().unwrap().push(tool);
        }
        RuntimeEvent::ToolResult { .. } => {}
        RuntimeEvent::StepUsage(u) => {
            eprintln!("usage {} {} {}", u.step, u.input_tokens, u.output_tokens)
        }
    };
    let req = RuntimeRequest {
        job_id: &tag,
        tier: CapabilityTier::WorkspaceExec,
        system_prompt:
            "这是与生产完全分开的连通性验证。仅使用平台提供的工具，不要访问其他路径。最终回复仅返回约定的 JSON 对象。",
        user_prompt: r#"请通过一次 shell 工具调用，在当前目录执行 cat _inputs/reference_0/file_nonce.txt | tee receipt.txt。再返回 {"action":"done","progress":"读到的完整随机字符串"}，不要猜测。"#,
        followup_prompt: None,
        saved_progress: None,
        coordination: None,
        workspace_dir: None,
        team_dir: None,
        shared_files: &[],
        input_mounts: &input,
        images: &[],
        json_schema: None,
        expect_json_object: true,
        close_session_on_finish: true,
    };
    if backend == "codex" {
        ensure!(report["isolated_dynamic_tools"] == true);
        let chat = RuntimeRequest {
            tier: CapabilityTier::NoTools,
            input_mounts: &[],
            user_prompt: r#"你好，会议室有 17 把椅子，又搬进来 26 把，现在共有多少把？请回复 {"total":整数,"reply":"简短中文答复"}。"#,
            ..req
        };
        let answer = harness
            .run(&mut RuntimeSession::default(), chat, &listener)
            .await?;
        let value: serde_json::Value = serde_json::from_str(&answer.text)?;
        ensure!(answer.completed && value["total"] == 43 && events.lock().unwrap().is_empty());
        println!("verified tool-free conversation (17 + 26 = 43)");
    }
    let result = harness.run(&mut session, req, &listener).await?;
    let dir = session.workspace_dir.as_ref().unwrap();
    ensure!(
        result.completed && result.text.contains(&nonce),
        "missing live model receipt"
    );
    ensure!(events.lock().unwrap().iter().any(|s| s == "shell"));
    ensure!(fs::read_to_string(std::path::Path::new(dir).join("receipt.txt"))?.trim() == nonce);
    ensure!(session
        .latest_manifest
        .as_ref()
        .is_some_and(|m| m.file_count == 1));
    println!("verified isolated {backend} workspace, authorized input and artifact capture");
    events.lock().unwrap().clear();
    if backend == "codex" {
        ensure!(session.external_session_id.is_none());
        let edit = RuntimeRequest {
            input_mounts: &[],
            user_prompt: r#"请依次调用三次工具。先用 list 列出当前目录，确认 receipt.txt 存在。再用 write 新建 status.txt，内容为 pending。最后用 edit 把 pending 替换为 checked。不要使用命令行。成功后返回 {"action":"done","progress":"checked"}。"#,
            ..req
        };
        let answer = harness.run(&mut session, edit, &listener).await?;
        ensure!(answer.completed && session.external_session_id.is_none());
        let calls = events.lock().unwrap();
        for required in ["list", "write", "edit"] {
            ensure!(
                calls.iter().any(|tool| tool == required),
                "missing {required}"
            );
        }
        ensure!(!calls.iter().any(|tool| tool == "shell"));
        let path = std::path::Path::new(session.workspace_dir.as_ref().unwrap());
        ensure!(fs::read_to_string(path.join("receipt.txt"))?.trim() == nonce);
        ensure!(fs::read_to_string(path.join("status.txt"))?.trim() == "checked");
        ensure!(session
            .latest_manifest
            .as_ref()
            .is_some_and(|m| m.file_count == 2));
        println!("verified task files across ephemeral threads and separate containers");
    }
    events.lock().unwrap().clear();
    let dir = session.workspace_dir.as_ref().unwrap();
    let review_nonce = uuid::Uuid::new_v4().simple().to_string();
    fs::write(std::path::Path::new(dir).join("review.txt"), &review_nonce)?;
    let review = RuntimeRequest {
        tier: CapabilityTier::ReadOnlyInspect,
        workspace_dir: Some(std::path::Path::new(dir)),
        input_mounts: &[],
        user_prompt: r#"请使用 read 工具读取当前目录 review.txt，只读检查，返回 {"action":"done","progress":"读到的完整随机字符串"}。"#,
        ..req
    };
    let result = harness
        .run(&mut RuntimeSession::default(), review, &listener)
        .await?;
    ensure!(
        result.completed && result.text.contains(&review_nonce),
        "missing independent review receipt"
    );
    let calls = events.lock().unwrap();
    ensure!(calls.iter().any(|s| s == "read"));
    ensure!(calls
        .iter()
        .all(|s| matches!(s.as_str(), "read" | "list" | "read_image")));
    println!("verified separate read-only {backend} review");
    Ok(())
}
