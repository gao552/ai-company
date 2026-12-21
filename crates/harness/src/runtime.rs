//! Vendor-neutral local Agent Harness runtime contract.
//!
//! Designed so DSH Desktop, Antigravity (`agy`), Codex (`codex`), and offline
//! mock backends share the exact same scheduling and capability-isolation
//! interface without leaking vendor details into `apps/server`.
use crate::{
    artifact_store::{ArtifactRef, ManifestRef},
    git_repo::GitRef,
    Files,
};
use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};

/// Capability boundary enforced at the harness/tool layer per job stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityTier {
    /// Structured decision with optional inline previews (meeting, kickoff, plan, unblock, reflect).
    /// No filesystem write or shell execution tools are exposed.
    NoTools,
    /// Read-only inspection over a materialized delivery snapshot (review).
    /// Read and image inspection only; write/edit/exec are physically disabled.
    ReadOnlyInspect,
    /// Full isolated workspace execution (execute, file-heavy integrate).
    WorkspaceExec,
}

#[derive(Clone, Debug)]
pub struct SharedFile {
    pub name: String,
    pub content: String,
}

#[derive(Clone, Debug)]
pub enum InputMount {
    ProjectFile {
        name: String,
        bytes: Vec<u8>,
    },
    Artifact {
        input_name: String,
        artifact: ArtifactRef,
    },
    Manifest {
        input_name: String,
        manifest: ManifestRef,
    },
    GitRef {
        input_name: String,
        git_ref: GitRef,
    },
}

impl InputMount {
    fn preview_name(index: usize) -> String {
        format!("preview_{}.jpg", index + 1)
    }

    /// Number previews in the same order as the inline material references.
    pub fn project_preview(index: usize, jpeg: &str) -> Result<Self> {
        Ok(Self::ProjectFile {
            name: Self::preview_name(index),
            bytes: STANDARD.decode(jpeg)?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeImage {
    pub mime_type: String,
    pub base64_data: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RuntimeSession {
    #[serde(default)]
    pub backend: String,
    /// Recovery boundary shared by all execution backends, distinct from the prompt digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_epoch: Option<String>,
    #[serde(
        default,
        alias = "dsh_session_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub external_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_dir: Option<String>,
    #[serde(
        default,
        alias = "dsh_home_dir",
        skip_serializing_if = "Option::is_none"
    )]
    pub home_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_hash: Option<String>,
    /// Last complete, ordered set of project previews delivered to this thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounted_preview_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_scope: Option<String>,
    #[serde(default)]
    pub usage_offset: u64,
    /// Digest only. The current authorized snapshot is always supplied by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordination_hash: Option<String>,
    /// One rejected, structured work plan, scoped to the next repair on this thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_draft: Option<Value>,
    #[serde(default)]
    pub files: Files,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_manifest_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_manifest: Option<ManifestRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_store_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_slot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_git_ref: Option<GitRef>,
}

impl RuntimeSession {
    /// Check the outer checkpoint before deserializing or migrating private backend state.
    /// Legacy, missing, malformed and duplicate markers cannot authorize a restore.
    pub fn matches_epoch(bytes: &[u8], expected: &str) -> bool {
        #[derive(Deserialize)]
        struct Header {
            execution_epoch: String,
        }
        !expected.trim().is_empty()
            && serde_json::from_slice::<Header>(bytes)
                .is_ok_and(|header| header.execution_epoch == expected)
    }

    pub fn from_bytes(bytes: &[u8], expected_backend: &str) -> Self {
        if let Ok(parsed) = serde_json::from_slice::<Self>(bytes) {
            if parsed.backend == expected_backend {
                return parsed;
            }
        }
        // Carry over workspace files if migrating from another backend snapshot.
        let mut s = Self {
            backend: expected_backend.to_owned(),
            ..Self::default()
        };
        if let Ok(val) = serde_json::from_slice::<Value>(bytes) {
            s.execution_epoch = val["execution_epoch"].as_str().map(str::to_owned);
            if let Ok(files) = serde_json::from_value(val["files"].clone()) {
                s.files = files;
            }
            if let Some(mid) = val["latest_manifest_id"].as_str() {
                s.latest_manifest_id = Some(mid.to_owned());
            }
            if let Ok(mref) = serde_json::from_value(val["latest_manifest"].clone()) {
                s.latest_manifest = Some(mref);
            }
            // Container jobs restore only the job's snapshot in the current
            // epoch's workspace. Never import another backend's host paths.
            if s.execution_epoch.is_some() {
                return s;
            }
            if let Some(root) = val["artifact_store_root"].as_str() {
                s.artifact_store_root = Some(root.to_owned());
            }
            if let Some(root) = val["git_repo_root"].as_str() {
                s.git_repo_root = Some(root.to_owned());
            }
            if let Some(slot) = val["git_slot_id"].as_str() {
                s.git_slot_id = Some(slot.to_owned());
            }
            if let Some(branch) = val["git_branch"].as_str() {
                s.git_branch = Some(branch.to_owned());
            }
            if let Ok(gref) = serde_json::from_value(val["latest_git_ref"].clone()) {
                s.latest_git_ref = Some(gref);
            }
        }
        s
    }
}

pub fn prompt_digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub(crate) struct PreviewDelivery<'a> {
    pub images: &'a [RuntimeImage],
    key: Option<String>,
}

impl PreviewDelivery<'_> {
    pub fn finish(self, session: &mut RuntimeSession, completed: bool) {
        session.mounted_preview_hash = self
            .key
            .filter(|_| completed && session.external_session_id.is_some());
    }
}

impl RuntimeSession {
    /// Called only once the workspace has been materialized and the backend has
    /// confirmed whether the previous thread was actually restored.
    pub(crate) fn preview_delivery<'a>(
        &self,
        req: &RuntimeRequest<'a>,
        thread: &str,
        resumed: bool,
        text: &mut String,
    ) -> PreviewDelivery<'a> {
        let key = self.preview_key(req, thread);
        let repeated = resumed
            && req.followup_prompt.is_some_and(|s| !s.trim().is_empty())
            && key.is_some()
            && key == self.mounted_preview_hash;
        let images: &[RuntimeImage] = if repeated {
            text.push_str(
                "\n本轮参考图与此前相同，仍可按编号在授权输入清单中的 file_preview_N.jpg 查看。",
            );
            &[]
        } else {
            req.images
        };
        PreviewDelivery { images, key }
    }

    fn preview_key(&self, req: &RuntimeRequest<'_>, thread: &str) -> Option<String> {
        if req.tier != CapabilityTier::WorkspaceExec
            || req.close_session_on_finish
            || req.images.is_empty()
            || thread.is_empty()
        {
            return None;
        }
        // The server appends the numbered previews after all original inputs.
        // Never suppress an image if even one item lacks an exact mounted copy.
        let start = req.input_mounts.len().checked_sub(req.images.len())?;
        let mut hash = Sha256::new();
        let scope = (req.job_id, thread, &self.execution_epoch, &self.prompt_hash);
        hash.update(serde_json::to_vec(&scope).ok()?);
        for (i, (image, mount)) in req
            .images
            .iter()
            .zip(&req.input_mounts[start..])
            .enumerate()
        {
            let InputMount::ProjectFile { name, bytes } = mount else {
                return None;
            };
            if image.mime_type != "image/jpeg"
                || *name != InputMount::preview_name(i)
                || STANDARD.encode(bytes) != image.base64_data
            {
                return None;
            }
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        Some(format!("{:x}", hash.finalize()))
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RuntimeRequest<'a> {
    pub job_id: &'a str,
    pub tier: CapabilityTier,
    pub system_prompt: &'a str,
    pub user_prompt: &'a str,
    /// Backend continuation only. Can include collaboration and plan-repair hints.
    pub followup_prompt: Option<&'a str>,
    /// Current job's scoped progress for read_context, even in a fresh thread.
    pub saved_progress: Option<&'a str>,
    /// Current, permission-scoped collaboration data, for on-demand rereads.
    pub coordination: Option<&'a Value>,
    pub workspace_dir: Option<&'a Path>,
    /// Shared working directory of the authenticated department or subgroup.
    /// All private mounts, caches and session state remain outside it.
    pub team_dir: Option<&'a Path>,
    pub shared_files: &'a [SharedFile],
    pub input_mounts: &'a [InputMount],
    pub images: &'a [RuntimeImage],
    pub json_schema: Option<&'a Value>,
    pub expect_json_object: bool,
    pub close_session_on_finish: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RuntimeStepUsage {
    pub usage_kind: Option<&'static str>,
    pub context_used: Option<u64>,
    pub step: u64,
    pub elapsed_ms: u128,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
}

#[derive(Clone, Debug)]
pub enum RuntimeEvent {
    ToolCall {
        id: uuid::Uuid,
        step: u64,
        tool: String,
    },
    ToolResult {
        id: uuid::Uuid,
        status: &'static str,
        exit: Option<i32>,
    },
    StepUsage(RuntimeStepUsage),
}

impl RuntimeEvent {
    pub fn start_tool(emit: EventCallback<'_>, step: u64, tool: &str) -> uuid::Uuid {
        let id = uuid::Uuid::new_v4();
        emit(Self::ToolCall {
            id,
            step,
            tool: tool.to_owned(),
        });
        id
    }

    pub fn finish_tool(emit: EventCallback<'_>, id: uuid::Uuid, data: &Value) {
        Self::report_result(emit, id, data, true)
    }

    fn report_result(emit: EventCallback<'_>, id: uuid::Uuid, data: &Value, brokered: bool) {
        let exit = data["exit"]
            .as_i64()
            .or_else(|| data["exitCode"].as_i64())
            .and_then(|x| i32::try_from(x).ok());
        let status = match data["status"].as_str() {
            Some("declined" | "denied" | "rejected") => "denied",
            Some("cancelled" | "canceled" | "interrupted") => "interrupted",
            Some("timeout" | "timed_out") => "timeout",
            _ if exit.is_some_and(|code| code != 0) => "exit_error",
            _ if data["error"].is_string() => match data["error"].as_str().unwrap() {
                e if e.contains("timeout") || e.contains("超时") => "timeout",
                "tool is not available in this stage" | "protected input or workspace root" => {
                    "denied"
                }
                "tool unavailable" | "sandbox disabled" | "unsupported tool" => "unavailable",
                "file not found" => "not_found",
                "invalid relative path"
                | "invalid workspace path"
                | "unexpected argument or type"
                | "missing string argument"
                | "invalid arguments JSON"
                | "arguments must be an object"
                | "empty command"
                | "empty query" => "invalid_input",
                _ => "failed",
            },
            Some("failed" | "error") => "failed",
            _ if !data["error"].is_null()
                || data["success"] == false
                || data["isError"] == true =>
            {
                "failed"
            }
            Some("completed" | "success" | "ok") => "ok",
            _ if exit == Some(0) || data["success"] == true => "ok",
            _ if brokered && data.get("status").is_none() => "ok",
            _ => "unknown",
        };
        emit(Self::ToolResult { id, status, exit });
    }
}

/// Match native notifications by their provider ID, never by tool name.
/// Only locally generated IDs and public status fields leave the adapter.
#[derive(Default)]
pub(crate) struct NativeCalls(HashMap<String, uuid::Uuid>);

impl NativeCalls {
    pub(crate) fn start(&mut self, emit: EventCallback<'_>, step: u64, key: &Value, name: &str) {
        if key.is_null() {
            RuntimeEvent::start_tool(emit, step, name);
        } else {
            self.0
                .entry(key.to_string())
                .or_insert_with(|| RuntimeEvent::start_tool(emit, step, name));
        }
    }
    pub(crate) fn finish(&mut self, emit: EventCallback<'_>, key: &Value, data: &Value) {
        if let Some(id) = self.0.remove(&key.to_string()) {
            RuntimeEvent::report_result(emit, id, data, false);
        }
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeOutcome {
    pub text: String,
    pub completed: bool,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

pub type EventCallback<'a> = &'a (dyn Fn(RuntimeEvent) + Send + Sync);

#[async_trait]
pub trait AgentRuntime: Send + Sync {
    fn backend_id(&self) -> &'static str;

    /// None leaves progress and idle detection to the runtime.
    fn timeout_for(&self, tier: CapabilityTier) -> Option<Duration>;

    /// Verify that the local execution environment and sandbox isolation work
    /// under the current employee/user identity before dispatching jobs.
    async fn preflight(&self) -> Result<Value> {
        Ok(serde_json::json!({
            "backend": self.backend_id(),
            "status": "ok"
        }))
    }

    async fn run(
        &self,
        session: &mut RuntimeSession,
        req: RuntimeRequest<'_>,
        on_event: EventCallback<'_>,
    ) -> Result<RuntimeOutcome>;
}

/// Routes jobs to the appropriate local `AgentRuntime`.
/// The company default and an optional second backend can coexist in one
/// scheduler. The owner can update employment bindings between steps.
pub struct RuntimeRouter {
    default: Arc<dyn AgentRuntime>,
    overrides: HashMap<String, Arc<dyn AgentRuntime>>,
    bindings: Option<std::path::PathBuf>,
    isolation_image: Option<String>,
    preflights: HashMap<&'static str, tokio::sync::OnceCell<Value>>,
}

impl RuntimeRouter {
    pub fn new(default: Arc<dyn AgentRuntime>) -> Self {
        Self {
            preflights: HashMap::from([(default.backend_id(), tokio::sync::OnceCell::new())]),
            default,
            overrides: HashMap::new(),
            bindings: None,
            isolation_image: None,
        }
    }

    pub fn with_override(mut self, key: impl Into<String>, runtime: Arc<dyn AgentRuntime>) -> Self {
        self.preflights
            .insert(runtime.backend_id(), tokio::sync::OnceCell::new());
        self.overrides.insert(key.into(), runtime);
        self
    }

    pub fn with_isolation(mut self, image: String) -> Self {
        for proof in self.preflights.values_mut() {
            proof.take();
        }
        self.isolation_image = Some(image);
        self
    }

    pub fn with_bindings(mut self, path: std::path::PathBuf) -> Self {
        self.bindings = Some(path);
        self
    }

    /// Resolve once per scheduling step. Changing the owner's file cannot split
    /// an execution and its assessment between providers. Never silently fall back.
    pub fn for_employee(&self, employment: &str) -> Result<&dyn AgentRuntime> {
        let Some(path) = &self.bindings else {
            return Ok(self.default.as_ref());
        };
        let bindings: HashMap<String, String> =
            serde_json::from_slice(&std::fs::read(path).context("无法读取员工运行环境设置")?)
                .context("员工运行环境设置无效")?;
        match bindings.get(employment) {
            Some(name) if name != self.default.backend_id() => self
                .overrides
                .get(name)
                .map(Arc::as_ref)
                .context("指定的员工运行环境不可用，请检查 DSH 或 Codex 配置"),
            _ => Ok(self.default.as_ref()),
        }
    }

    /// Only cache a successful preflight for the selected backend. An
    /// unverified override fails its own job without changing the default.
    async fn check(&self, runtime: &dyn AgentRuntime) -> Result<&Value> {
        let backend = runtime.backend_id();
        self.preflights
            .get(backend)
            .context("未注册的员工运行环境")?
            .get_or_try_init(|| async {
                let report = runtime.preflight().await?;
                if let Some(image) = &self.isolation_image {
                    ensure!(
                        report["backend"] == backend
                            && report["execution"] == "disposable-container"
                            && report["image"] == image.as_str()
                            && report["network"] == "none"
                            && report["native_tools"] == false
                            && (backend != "codex" || report["isolated_dynamic_tools"] == true)
                            && [
                                "isolation_enforced",
                                "cross_employee_read_denied",
                                "cross_employee_write_denied",
                                "control_plane_canary_hidden",
                                "child_checked",
                                "host_environment_filtered",
                                "workspace_write_ok",
                                "input_read_only",
                                "review_read_only",
                            ]
                            .iter()
                            .all(|&key| report[key] == true),
                        "{backend} 缺少有效的容器隔离证明"
                    );
                }
                Ok(report)
            })
            .await
    }

    pub async fn preflight(&self) -> Result<Value> {
        self.check(self.default.as_ref()).await.cloned()
    }

    pub async fn ensure_ready(&self, runtime: &dyn AgentRuntime) -> Result<()> {
        if self.isolation_image.is_some() || runtime.backend_id() != self.default.backend_id() {
            self.check(runtime).await?;
        }
        Ok(())
    }

    pub fn resolve(&self, profile_key: Option<&str>) -> &dyn AgentRuntime {
        profile_key
            .and_then(|k| self.overrides.get(k))
            .map(Arc::as_ref)
            .unwrap_or(self.default.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_outcomes_match_ids_and_keep_only_metadata() {
        let events = std::sync::Mutex::new(Vec::new());
        let emit = |e| events.lock().unwrap().push(e);
        let mut native = NativeCalls::default();
        let a = serde_json::json!("a");
        let b = serde_json::json!("b");
        native.start(&emit, 1, &a, "commandExecution");
        native.start(&emit, 1, &a, "commandExecution"); // duplicate notification
        native.start(&emit, 1, &b, "fileChange");
        native.finish(&emit, &b, &serde_json::json!({"status":"completed"}));
        native.finish(
            &emit,
            &a,
            &serde_json::json!({"status":"completed","exitCode":7,"output":"private"}),
        );
        let events = events.lock().unwrap();
        assert!(
            matches!(&events[..],[RuntimeEvent::ToolCall{id:first,..},RuntimeEvent::ToolCall{id:second,..},
            RuntimeEvent::ToolResult{id:b,status:"ok",..},RuntimeEvent::ToolResult{id:a,status:"exit_error",exit:Some(7)}] if first==a && second==b)
        );
        assert!(!format!("{events:?}").contains("private"));
    }

    #[test]
    fn tool_outcomes_distinguish_missing_receipts_and_brokered_errors() {
        for (reply, brokered, expected) in [
            (serde_json::json!({}), false, "unknown"),
            (serde_json::json!({"exit":0}), true, "ok"),
            (
                serde_json::json!({"error":"command timeout"}),
                true,
                "timeout",
            ),
            (
                serde_json::json!({"error":"file not found"}),
                true,
                "not_found",
            ),
            (
                serde_json::json!({"error":"tool is not available in this stage"}),
                true,
                "denied",
            ),
            (
                serde_json::json!({"status":"completed","error":"private path"}),
                false,
                "failed",
            ),
        ] {
            let emit = |e| {
                assert!(matches!(e, RuntimeEvent::ToolResult {status, ..} if status == expected))
            };
            RuntimeEvent::report_result(&emit, uuid::Uuid::new_v4(), &reply, brokered);
        }
    }

    fn preview_request<'a>(
        images: &'a [RuntimeImage],
        input_mounts: &'a [InputMount],
    ) -> RuntimeRequest<'a> {
        RuntimeRequest {
            job_id: "task",
            tier: CapabilityTier::WorkspaceExec,
            system_prompt: "system",
            user_prompt: "first",
            followup_prompt: Some("continue"),
            saved_progress: None,
            coordination: None,
            workspace_dir: None,
            team_dir: None,
            shared_files: &[],
            input_mounts,
            images,
            json_schema: None,
            expect_json_object: false,
            close_session_on_finish: false,
        }
    }

    #[test]
    fn mounted_previews_require_a_completed_turn_and_confirmed_resume() {
        let images = [RuntimeImage {
            mime_type: "image/jpeg".into(),
            base64_data: STANDARD.encode(b"frame"),
        }];
        let mounts = [InputMount::project_preview(0, &images[0].base64_data).unwrap()];
        let req = preview_request(&images, &mounts);
        let mut session = RuntimeSession {
            backend: "dsh".into(),
            external_session_id: Some("thread".into()),
            ..Default::default()
        };
        let mut text = String::new();
        let first = session.preview_delivery(&req, "thread", false, &mut text);
        assert_eq!(first.images.len(), 1);
        first.finish(&mut session, false);
        let retry = session.preview_delivery(&req, "thread", true, &mut text);
        assert_eq!(retry.images.len(), 1);
        retry.finish(&mut session, true);
        let serialized = serde_json::to_vec(&session).unwrap();
        let restored = RuntimeSession::from_bytes(&serialized, "dsh");
        let migrated = RuntimeSession::from_bytes(&serialized, "codex");
        assert!(migrated.mounted_preview_hash.is_none());
        for (id, resumed) in [("thread", false), ("replacement", true)] {
            let sent = restored.preview_delivery(&req, id, resumed, &mut text);
            assert_eq!(sent.images.len(), 1);
        }
        assert!(text.is_empty());
        let repeated = restored.preview_delivery(&req, "thread", true, &mut text);
        assert!(repeated.images.is_empty());
        assert!(text.contains("file_preview_N.jpg"));
    }

    #[test]
    fn changed_previews_and_review_evidence_are_delivered_in_full() {
        let images = ["one", "two"].map(|s| RuntimeImage {
            mime_type: "image/jpeg".into(),
            base64_data: STANDARD.encode(s),
        });
        let mounts = [
            InputMount::ProjectFile {
                name: "original".into(),
                bytes: b"original".to_vec(),
            },
            InputMount::project_preview(0, &images[0].base64_data).unwrap(),
            InputMount::project_preview(1, &images[1].base64_data).unwrap(),
        ];
        let req = preview_request(&images, &mounts);
        let mut session = RuntimeSession {
            external_session_id: Some("thread".into()),
            ..Default::default()
        };
        let mut text = String::new();
        let initial = session.preview_delivery(&req, "thread", false, &mut text);
        initial.finish(&mut session, true);
        assert!(session.mounted_preview_hash.is_some());
        let swapped = [images[1].clone(), images[0].clone()];
        let changed = [
            InputMount::project_preview(0, &swapped[0].base64_data).unwrap(),
            InputMount::project_preview(1, &swapped[1].base64_data).unwrap(),
        ];
        for request in [
            RuntimeRequest {
                tier: CapabilityTier::NoTools,
                ..req
            },
            RuntimeRequest {
                tier: CapabilityTier::ReadOnlyInspect,
                ..req
            },
            RuntimeRequest {
                input_mounts: &[],
                ..req
            },
            RuntimeRequest {
                input_mounts: &changed,
                ..req
            },
            RuntimeRequest {
                followup_prompt: None,
                ..req
            },
            RuntimeRequest {
                job_id: "other",
                ..req
            },
            preview_request(&swapped, &changed),
        ] {
            let batch = session.preview_delivery(&request, "thread", true, &mut text);
            assert_eq!(batch.images.len(), 2);
            assert_eq!(batch.images[0].base64_data, request.images[0].base64_data);
        }
        assert!(text.is_empty());
    }

    struct Mock(&'static str, std::sync::Mutex<Vec<Value>>);

    #[async_trait]
    impl AgentRuntime for Mock {
        fn backend_id(&self) -> &'static str {
            self.0
        }
        fn timeout_for(&self, _: CapabilityTier) -> Option<Duration> {
            Some(Duration::from_secs(1))
        }
        async fn preflight(&self) -> Result<Value> {
            self.1.lock().unwrap().pop().context("unexpected preflight")
        }
        async fn run(
            &self,
            _: &mut RuntimeSession,
            _: RuntimeRequest<'_>,
            _: EventCallback<'_>,
        ) -> Result<RuntimeOutcome> {
            unreachable!()
        }
    }

    #[test]
    fn bindings_change_between_decisions_and_never_silently_fallback() {
        let path = std::env::temp_dir().join(format!("routes-{}.json", uuid::Uuid::new_v4()));
        let router = RuntimeRouter::new(Arc::new(Mock("dsh", Default::default())))
            .with_override("codex", Arc::new(Mock("codex", Default::default())))
            .with_bindings(path.clone());
        assert!(router.for_employee("a").is_err());
        std::fs::write(&path, r#"{"a":"codex"}"#).unwrap();
        let active = router.for_employee("a").unwrap();
        assert_eq!(router.for_employee("b").unwrap().backend_id(), "dsh");
        std::fs::write(&path, r#"{"a":"dsh","b":"unknown"}"#).unwrap();
        assert_eq!(active.backend_id(), "codex");
        assert_eq!(router.for_employee("a").unwrap().backend_id(), "dsh");
        assert!(router.for_employee("b").is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn isolated_backend_switch_requires_a_fresh_passing_proof() {
        use serde_json::json;
        let dsh = json!({
            "backend":"dsh", "execution":"disposable-container", "image":"pinned",
            "network":"none", "native_tools":false, "isolation_enforced":true,
            "cross_employee_read_denied":true, "cross_employee_write_denied":true,
            "input_read_only":true, "control_plane_canary_hidden":true, "child_checked":true,
            "host_environment_filtered":true, "review_read_only":true, "workspace_write_ok":true
        });
        let mut codex = dsh.clone();
        codex["backend"] = json!("codex");
        codex["isolated_dynamic_tools"] = json!(true);
        let mut answers = vec![codex.clone()];
        for (key, bad_value) in [
            ("backend", json!("dsh")),
            ("image", json!("different")),
            ("native_tools", json!(true)),
            ("review_read_only", Value::Null),
            ("isolated_dynamic_tools", json!(false)),
        ] {
            let mut bad = codex.clone();
            bad[key] = bad_value;
            answers.push(bad);
        }
        let failures = answers.len() - 1;
        let router = RuntimeRouter::new(Arc::new(Mock("dsh", vec![dsh.clone()].into())))
            .with_override("codex", Arc::new(Mock("codex", answers.into())))
            .with_isolation("pinned".into());
        assert_eq!(router.preflight().await.unwrap(), dsh);
        let other = router.resolve(Some("codex"));
        for _ in 0..failures {
            assert!(router.ensure_ready(other).await.is_err());
        }
        // Both workers use a single successful verification after repair.
        tokio::try_join!(router.ensure_ready(other), router.ensure_ready(other)).unwrap();
        router.ensure_ready(router.resolve(None)).await.unwrap();
        let moved = router.with_isolation("replacement".into());
        assert!(moved.preflight().await.is_err());
    }

    #[test]
    fn execution_epoch_must_be_explicit_and_match_the_outer_checkpoint() {
        let legacy = RuntimeSession {
            backend: "dsh".into(),
            external_session_id: Some("old-session".into()),
            home_dir: Some("old-home".into()),
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&legacy).unwrap();
        assert!(!RuntimeSession::matches_epoch(&bytes, "after"));
        assert!(!RuntimeSession::matches_epoch(
            br#"{"files":{"execution_epoch":"after"}}"#,
            "after"
        ));
        assert!(!RuntimeSession::matches_epoch(
            br#"{"execution_epoch":"after","execution_epoch":"before"}"#,
            "after"
        ));
        assert!(!RuntimeSession::matches_epoch(b"invalid", "after"));
        let tagged = RuntimeSession {
            execution_epoch: Some("after".into()),
            ..legacy
        };
        let bytes = serde_json::to_vec(&tagged).unwrap();
        assert!(!RuntimeSession::matches_epoch(&bytes, "before"));
        assert!(RuntimeSession::matches_epoch(&bytes, "after"));
        assert_eq!(
            RuntimeSession::from_bytes(&bytes, "codex").execution_epoch,
            tagged.execution_epoch
        );
    }

    #[test]
    fn backend_switch_carries_delivery_but_no_private_session() {
        let original = RuntimeSession {
            backend: "codex".into(),
            external_session_id: Some("private".into()),
            codex_scope: Some("scope".into()),
            home_dir: Some("home".into()),
            workspace_dir: Some("work".into()),
            latest_manifest_id: Some("snapshot".into()),
            files: Files::from([("work.txt".into(), "result".into())]),
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&original).unwrap();
        let migrated = RuntimeSession::from_bytes(&bytes, "dsh");
        assert_eq!(migrated.files, original.files);
        assert_eq!(migrated.latest_manifest_id, original.latest_manifest_id);
        assert!(
            migrated.external_session_id.is_none()
                && migrated.home_dir.is_none()
                && migrated.codex_scope.is_none()
                && migrated.workspace_dir.is_none()
        );
        assert_eq!(
            RuntimeSession::from_bytes(&bytes, "codex").external_session_id,
            original.external_session_id
        );
    }

    #[test]
    fn isolated_backend_switch_discards_host_paths_and_session_state_both_ways() {
        for (old, new) in [("codex", "dsh"), ("dsh", "codex")] {
            let session = RuntimeSession {
                backend: old.into(),
                execution_epoch: Some("current".into()),
                external_session_id: Some("private".into()),
                usage_offset: 42,
                codex_scope: Some("scope".into()),
                coordination_hash: Some("previous".into()),
                plan_draft: Some(serde_json::json!({"key":"private"})),
                home_dir: Some("home".into()),
                workspace_dir: Some("work".into()),
                artifact_store_root: Some("old-store".into()),
                git_repo_root: Some("old-repo".into()),
                latest_manifest_id: Some("snapshot".into()),
                files: Files::from([("work.txt".into(), "result".into())]),
                ..Default::default()
            };
            let bytes = serde_json::to_vec(&session).unwrap();
            let migrated = RuntimeSession::from_bytes(&bytes, new);
            let expected = RuntimeSession {
                backend: new.into(),
                execution_epoch: session.execution_epoch,
                latest_manifest_id: session.latest_manifest_id,
                files: session.files,
                ..Default::default()
            };
            assert_eq!(
                serde_json::to_value(migrated).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
        }
    }
}
