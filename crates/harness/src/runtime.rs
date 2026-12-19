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
use anyhow::{Context, Result};
use async_trait::async_trait;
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

#[derive(Clone, Debug)]
pub struct RuntimeImage {
    pub mime_type: String,
    pub base64_data: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RuntimeSession {
    #[serde(default)]
    pub backend: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_scope: Option<String>,
    #[serde(default)]
    pub usage_offset: u64,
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
            if let Ok(files) = serde_json::from_value(val["files"].clone()) {
                s.files = files;
            }
            if let Some(mid) = val["latest_manifest_id"].as_str() {
                s.latest_manifest_id = Some(mid.to_owned());
            }
            if let Ok(mref) = serde_json::from_value(val["latest_manifest"].clone()) {
                s.latest_manifest = Some(mref);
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

#[derive(Clone, Copy, Debug)]
pub struct RuntimeRequest<'a> {
    pub job_id: &'a str,
    pub tier: CapabilityTier,
    pub system_prompt: &'a str,
    pub user_prompt: &'a str,
    pub followup_prompt: Option<&'a str>,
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
    pub step: u64,
    pub elapsed_ms: u128,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
}

#[derive(Clone, Debug)]
pub enum RuntimeEvent {
    ToolCall { step: u64, tool: String },
    StepUsage(RuntimeStepUsage),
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

    fn timeout_for(&self, tier: CapabilityTier) -> Duration;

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
    secondary_ready: tokio::sync::OnceCell<()>,
}

impl RuntimeRouter {
    pub fn new(default: Arc<dyn AgentRuntime>) -> Self {
        Self {
            default,
            overrides: HashMap::new(),
            bindings: None,
            secondary_ready: tokio::sync::OnceCell::new(),
        }
    }

    pub fn with_override(mut self, key: impl Into<String>, runtime: Arc<dyn AgentRuntime>) -> Self {
        self.overrides.insert(key.into(), runtime);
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

    pub async fn ensure_ready(&self, runtime: &dyn AgentRuntime) -> Result<()> {
        if runtime.backend_id() != self.default.backend_id() {
            self.secondary_ready
                .get_or_try_init(|| async { runtime.preflight().await.map(|_| ()) })
                .await?;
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

    struct Mock(&'static str);

    #[async_trait]
    impl AgentRuntime for Mock {
        fn backend_id(&self) -> &'static str {
            self.0
        }
        fn timeout_for(&self, _: CapabilityTier) -> Duration {
            Duration::from_secs(1)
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
        let router = RuntimeRouter::new(Arc::new(Mock("dsh")))
            .with_override("codex", Arc::new(Mock("codex")))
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
}
