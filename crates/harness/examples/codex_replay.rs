//! Run with tests/codex_replay.py. All model responses come from its loopback server.
use ai_company_harness::{
    codex::CodexRuntime,
    runtime::{AgentRuntime, CapabilityTier, RuntimeEvent, RuntimeRequest, RuntimeSession},
};
use anyhow::{ensure, Result};
use serde_json::json;
use std::{env, fs, path::PathBuf, sync::Mutex, time::Duration};

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(env::var("AI_COMPANY_EXECUTION_EPOCH").as_deref() == Ok("offline_codex_test"));
    ensure!(env::var("RUNTIME_CODEX_MODEL").as_deref() == Ok("offline-test-model"));
    let home = PathBuf::from(env::var("RUNTIME_CODEX_HOME")?);
    let port: u16 = env::var("TEST_CODEX_PORT")?.parse()?;
    ensure!(fs::read_to_string(home.join("config.toml"))?
        .contains(&format!("base_url = \"http://127.0.0.1:{port}/v1\"")));
    let workspace = PathBuf::from(env::var("RUNTIME_WORKSPACE_ROOT")?);
    let dir = workspace.join("review");
    fs::create_dir_all(&dir)?;
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode(
        &[40, 110, 160],
        1,
        1,
        image::ExtendedColorType::Rgb8,
    )?;
    fs::write(dir.join("a.jpg"), &jpeg)?;
    fs::write(dir.join("b.jpg"), &jpeg)?;
    let runtime = CodexRuntime::from_env(Duration::from_secs(60));
    let data = json!({"colleagues":["roster_marker"]});
    for tier in [
        CapabilityTier::WorkspaceExec,
        CapabilityTier::ReadOnlyInspect,
    ] {
        let exec = tier == CapabilityTier::WorkspaceExec;
        let task = if exec {
            "fixture_exec"
        } else {
            "fixture_review"
        };
        let req = RuntimeRequest {
            job_id: task,
            tier,
            system_prompt: "private_marker",
            user_prompt: task,
            followup_prompt: None,
            saved_progress: exec.then_some("progress_marker"),
            coordination: exec.then_some(&data),
            workspace_dir: Some(&dir),
            team_dir: None,
            shared_files: &[],
            input_mounts: &[],
            images: &[],
            json_schema: None,
            expect_json_object: true,
            close_session_on_finish: true,
        };
        let usages = Mutex::new(Vec::new());
        let result = runtime
            .run(&mut RuntimeSession::default(), req, &|event| {
                if let RuntimeEvent::StepUsage(usage) = event {
                    usages.lock().unwrap().push(usage);
                }
            })
            .await?;
        let events = usages.into_inner().unwrap();
        ensure!(result.completed && result.text.contains("replay_ok"));
        ensure!(events.len() == if exec { 10 } else { 4 });
        ensure!(fs::read_to_string(dir.join("runs"))? == "x");
        ensure!(
            events
                .iter()
                .filter(|u| u.usage_kind == Some("codex_vision"))
                .count()
                == if exec { 2 } else { 1 }
        );
        ensure!(
            events.iter().all(|u| u.cache_read_tokens == Some(100)),
            "{events:?}"
        );
        ensure!(events.iter().map(|u| u.input_tokens as i64).sum::<i64>() == result.input_tokens);
        ensure!(events.iter().map(|u| u.output_tokens as i64).sum::<i64>() == result.output_tokens);
        println!(
            "{tier:?} replay passed. {} metered responses.",
            events.len()
        );
    }
    Ok(())
}
