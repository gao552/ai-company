//! Offline end-to-end check with a scripted ACP peer and a local, networkless
//! worker container. No vendor endpoint, employee session, or company database.
use ai_company_harness::{
    dsh::{DshConfig, DshHarness},
    runtime::{
        AgentRuntime, CapabilityTier, InputMount, RuntimeEvent, RuntimeImage, RuntimeRequest,
        RuntimeSession,
    },
};
use anyhow::{ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use std::{env, fs, path::PathBuf, sync::Mutex, time::Duration};

#[tokio::main]
async fn main() -> Result<()> {
    ensure!(env::var("AI_COMPANY_EXECUTION_EPOCH").as_deref() == Ok("offline_context_test"));
    let root = env::temp_dir().join(format!("context-replay-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&root)?;
    let result = run(&root).await;
    // The ACP child may still have its working directory open on Windows.
    for attempt in 0..=20 {
        match fs::remove_dir_all(&root) {
            Ok(()) => break,
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(32) && attempt < 20 => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    result
}

async fn run(root: &std::path::Path) -> Result<()> {
    let peer = include_str!("../../../tests/context_replay.mjs");
    let harness = DshHarness::new(DshConfig {
        exe: PathBuf::from(env::var("TEST_ACP_NODE")?),
        bin_js_url: format!("data:text/javascript;base64,{}", STANDARD.encode(peer)),
        workspace_root: root.to_owned(),
        temp_root: None,
        artifacts_root: Some(root.join("artifacts")),
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "offline-test".into(),
        api_key: None,
        effort: None,
        permission_mode: "workspace-write".into(),
        step_timeout: Duration::from_secs(30),
        acp_pool_size: 2,
    })?;
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode(
        &[40, 110, 160],
        1,
        1,
        image::ExtendedColorType::Rgb8,
    )?;
    let images = [RuntimeImage {
        mime_type: "image/jpeg".into(),
        base64_data: STANDARD.encode(&jpeg),
    }];
    let inputs = [InputMount::project_preview(0, &images[0].base64_data)?];
    let data = json!({"colleagues":["roster_marker"]});
    let mut session = RuntimeSession::default();
    let events = Mutex::new(Vec::new());
    let emit = |event| {
        if let RuntimeEvent::StepUsage(usage) = event {
            events.lock().unwrap().push(usage);
        }
    };
    let req = RuntimeRequest {
        job_id: "synthetic123",
        tier: CapabilityTier::WorkspaceExec,
        system_prompt: "private_marker",
        user_prompt: &format!("任务\n协作信息（仅供参考）：{data}"),
        followup_prompt: None,
        saved_progress: None,
        coordination: Some(&data),
        workspace_dir: None,
        team_dir: None,
        shared_files: &[],
        input_mounts: &inputs,
        images: &images,
        json_schema: None,
        expect_json_object: true,
        close_session_on_finish: false,
    };
    let first = harness.run(&mut session, req, &emit).await?;
    ensure!(
        first.completed && first.text.contains("first_ok"),
        "offline peer rejected the first run: {}",
        first.text
    );
    let follow = format!("resume_marker\n协作信息更新（仅供参考）：{data}");
    let next = harness
        .run(
            &mut session,
            RuntimeRequest {
                followup_prompt: Some(&follow),
                saved_progress: Some("resume_marker"),
                ..req
            },
            &emit,
        )
        .await?;
    ensure!(
        next.completed && next.text.contains("resume_ok"),
        "offline peer rejected the resume: {}",
        next.text
    );
    let events = events.into_inner().unwrap();
    ensure!(
        events
            .iter()
            .filter(|u| u.usage_kind == Some("vision"))
            .count()
            == 2
    );
    ensure!(
        events
            .iter()
            .filter(|u| u.usage_kind == Some("summary"))
            .count()
            == 1
    );
    ensure!(
        events
            .iter()
            .filter(|u| u.usage_kind == Some("unreported"))
            .count()
            == 1
    );
    ensure!(
        events.iter().map(|u| u.input_tokens as i64).sum::<i64>()
            == first.input_tokens + next.input_tokens
    );
    ensure!(
        events.iter().map(|u| u.output_tokens as i64).sum::<i64>()
            == first.output_tokens + next.output_tokens
    );
    println!(
        "Offline replay passed. {} metered events, including 2 visual questions and 1 summary.",
        events.len()
    );
    Ok(())
}
