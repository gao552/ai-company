use crate::task::{Result, TaskError};
use ai_company_domain::{
    identity::TaskId,
    task::{Participant, Task},
    EmploymentId,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
pub type Outputs = std::collections::BTreeMap<String, Value>;

/// Validate an immutable reference in the active project. Return the exact
/// file/directory snapshot to mount when the downstream task is authorized.
pub trait OutputStore: Send + Sync {
    fn freeze(&self, project: Option<Uuid>, workspace: &Value, reference: &Value) -> Option<Value>;

    /// Scope submission-specific references to the persisted task and assignee.
    /// An approved child Git reference arrives as its already frozen manifest.
    fn freeze_submission(
        &self,
        project: Option<Uuid>,
        workspace: &Value,
        _task: Uuid,
        _employee: Uuid,
        _key: &str,
        reference: &Value,
    ) -> Option<Value> {
        self.freeze(project, workspace, reference)
    }
}

/// A reported observation, independent of the decision to accept a delivery.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub method: String,
    pub outcome: String,
    pub evidence: String,
}

impl Verification {
    pub fn valid(&self) -> bool {
        matches!(self.outcome.as_str(), "passed" | "failed" | "inconclusive")
            && [(&self.method, 1000), (&self.evidence, 16000)]
                .into_iter()
                .all(|(s, limit)| {
                    !s.trim().is_empty() && !s.contains('\0') && s.chars().count() <= limit
                })
    }
}

pub const VALID_BINDING_KINDS: &[&str] = &["integer", "text", "artifact", "git_ref", "manifest"];
pub const REWORK_INLINE_SINGLE_MAX_CHARS: usize = 512;
pub const REWORK_INLINE_TOTAL_MAX_CHARS: usize = 2048;
pub const REWORK_PREVIEW_CHARS: usize = 120;
pub const REWORK_MAX_SAMPLE_PATHS: usize = 16;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub expected: i32,
    pub source: Uuid,
    pub output: String,
    pub input: String,
    pub kind: String,
    pub required_at: String,
}

impl Binding {
    pub fn validate(&self) -> Result<()> {
        validate_fields(&self.input, &self.output, &self.kind, &self.required_at)
    }
}

pub(crate) fn validate_fields(
    input: &str,
    output: &str,
    kind: &str,
    required_at: &str,
) -> Result<()> {
    if input.is_empty()
        || input.len() > 100
        || !input
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        || output.trim().is_empty()
        || !VALID_BINDING_KINDS.contains(&kind)
        || !matches!(required_at, "execute" | "integrate")
    {
        return Err(TaskError::Invalid);
    }
    Ok(())
}

pub fn is_reference_kind(kind: &str) -> bool {
    matches!(kind, "artifact" | "git_ref" | "manifest")
}

pub fn is_reference_value(value: &Value) -> bool {
    matches_kind(value, "artifact")
        || matches_kind(value, "git_ref")
        || matches_kind(value, "manifest")
}

pub fn is_valid_output_value(value: &Value) -> bool {
    matches_kind(value, "integer")
        || matches_kind(value, "text")
        || matches_kind(value, "artifact")
        || matches_kind(value, "git_ref")
        || matches_kind(value, "manifest")
}

/// Build a strictly bounded rework context from a returned submission so large
/// engineering projects never overflow the rework prompt.
///
/// - `manifest`, `artifact`, and `git_ref` outputs are passed as compact
///   references (with `sample_paths` capped to `REWORK_MAX_SAMPLE_PATHS`).
/// - Small inline strings (`<= 512` chars, cumulative `<= 2048` chars) and
///   integers remain inline for backward compatibility with lightweight tasks.
/// - Large text outputs are replaced by a `submission_output` reference carrying
///   `submission_version`, `submission_sha256`, `size_bytes`, and a short preview.
pub fn summarize_rework_submission(
    reason: &str,
    submission_version: i32,
    submission_sha256: &str,
    outputs: &Value,
) -> Value {
    let mut output_refs = serde_json::Map::new();
    let mut inline_chars = 0usize;
    if let Some(map) = outputs.as_object() {
        for (key, value) in map {
            let compact = if matches_kind(value, "manifest") {
                let mut obj = value.as_object().cloned().unwrap_or_default();
                if let Some(paths) = obj.get_mut("sample_paths").and_then(Value::as_array_mut) {
                    paths.truncate(REWORK_MAX_SAMPLE_PATHS);
                }
                Value::Object(obj)
            } else if matches_kind(value, "artifact")
                || matches_kind(value, "git_ref")
                || value.is_i64()
            {
                value.clone()
            } else if let Some(text) = value.as_str() {
                let char_len = text.chars().count();
                if char_len <= REWORK_INLINE_SINGLE_MAX_CHARS
                    && inline_chars + char_len <= REWORK_INLINE_TOTAL_MAX_CHARS
                {
                    inline_chars += char_len;
                    Value::String(text.to_owned())
                } else {
                    let preview_raw: String = text.chars().take(REWORK_PREVIEW_CHARS).collect();
                    let omitted_bytes = text.len().saturating_sub(preview_raw.len());
                    let preview = if omitted_bytes > 0 {
                        format!("{preview_raw}...")
                    } else {
                        preview_raw
                    };
                    json!({
                        "ref_type": "submission_output",
                        "key": key,
                        "submission_version": submission_version,
                        "submission_sha256": submission_sha256,
                        "size_bytes": text.len(),
                        "omitted_bytes": omitted_bytes,
                        "preview": preview,
                    })
                }
            } else {
                json!({
                    "ref_type": "submission_output",
                    "key": key,
                    "submission_version": submission_version,
                    "submission_sha256": submission_sha256,
                })
            };
            output_refs.insert(key.clone(), compact);
        }
    }
    json!({
        "reason": reason,
        "submission_version": submission_version,
        "submission_sha256": submission_sha256,
        "output_refs": output_refs,
    })
}

pub fn valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn valid_ref_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

pub fn valid_rel_path(s: &str) -> bool {
    if s.is_empty()
        || s.len() > 512
        || s.starts_with('/')
        || s.ends_with('/')
        || s.contains(['\\', '\0'])
        || s.chars().any(char::is_control)
    {
        return false;
    }
    s.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != ".." && !seg.contains(':'))
}

fn valid_git_branch(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && !s.contains("..")
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s.contains(['\\', '\0'])
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn matches_kind(value: &Value, kind: &str) -> bool {
    match kind {
        "integer" => value.as_i64().is_some(),
        "text" => value
            .as_str()
            .is_some_and(|s| !s.trim().is_empty() && !s.contains('\0')),
        "artifact" => {
            let Some(obj) = value.as_object() else {
                return false;
            };
            obj.get("ref_type").and_then(Value::as_str) == Some("artifact")
                && obj
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .is_some_and(valid_ref_id)
                && obj
                    .get("path")
                    .and_then(Value::as_str)
                    .is_some_and(valid_rel_path)
                && obj.get("size_bytes").and_then(Value::as_u64).is_some()
                && obj
                    .get("sha256")
                    .and_then(Value::as_str)
                    .is_some_and(valid_sha256_hex)
                && obj.get("media_type").is_none_or(|m| {
                    m.as_str().is_some_and(|s| {
                        !s.trim().is_empty() && s.len() <= 128 && !s.contains('\0')
                    })
                })
        }
        "manifest" => {
            let Some(obj) = value.as_object() else {
                return false;
            };
            obj.get("ref_type").and_then(Value::as_str) == Some("manifest")
                && obj
                    .get("manifest_id")
                    .and_then(Value::as_str)
                    .is_some_and(valid_ref_id)
                && obj
                    .get("root_sha256")
                    .and_then(Value::as_str)
                    .is_some_and(valid_sha256_hex)
                && obj.get("file_count").and_then(Value::as_u64).is_some()
                && obj.get("total_bytes").and_then(Value::as_u64).is_some()
                && obj
                    .get("binary_file_count")
                    .is_none_or(|b| b.as_u64().is_some())
                && obj.get("sample_paths").is_none_or(|sp| {
                    sp.as_array().is_some_and(|arr| {
                        arr.len() <= 64
                            && arr.iter().all(|p| p.as_str().is_some_and(valid_rel_path))
                    })
                })
        }
        "git_ref" => {
            let Some(obj) = value.as_object() else {
                return false;
            };
            let commit_ok = obj.get("commit").and_then(Value::as_str).is_some_and(|c| {
                (7..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_hexdigit())
            });
            obj.get("ref_type").and_then(Value::as_str) == Some("git_ref")
                && commit_ok
                && obj
                    .get("branch")
                    .is_none_or(|b| b.as_str().is_some_and(valid_git_branch))
                && obj.get("repo").is_none_or(|r| {
                    r.as_str().is_some_and(|s| {
                        !s.trim().is_empty() && s.len() <= 256 && !s.contains('\0')
                    })
                })
                && obj.get("summary").is_none_or(|s| {
                    s.as_str()
                        .is_some_and(|t| t.chars().count() <= 1000 && !t.contains('\0'))
                })
        }
        _ => false,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileDraft {
    pub name: String,
    pub content: String,
    pub audience: String,
    #[serde(default)]
    pub department_owned: bool,
    pub expected: Option<i32>,
}

impl FileDraft {
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty()
            || self.name.contains(['/', '\\'])
            || matches!(self.name.as_str(), "." | "..")
            || !matches!(self.audience.as_str(), "private" | "department" | "company")
            || (self.department_owned && self.audience == "private")
        {
            return Err(TaskError::Invalid);
        }
        Ok(())
    }
}

#[async_trait]
pub trait DeliveryStore: Send + Sync {
    async fn bind_input(&self, actor: Participant, id: TaskId, b: Binding) -> Result<Task>;
    async fn submission(
        &self,
        actor: Participant,
        id: TaskId,
        version: Option<i32>,
    ) -> Result<Value>;
    async fn task_inputs(&self, actor: EmploymentId, id: TaskId, phase: &str) -> Result<Value>;
    async fn save_file(
        &self,
        actor: EmploymentId,
        id: Option<Uuid>,
        draft: FileDraft,
    ) -> Result<Value>;
    async fn files(&self, actor: EmploymentId, id: Option<Uuid>) -> Result<Value>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn binding_kinds_accept_reference_contracts_and_reject_malformed() {
        for kind in VALID_BINDING_KINDS {
            assert!(validate_fields("asset_in", "asset_out", kind, "execute").is_ok());
            assert!(validate_fields("asset_in", "asset_out", kind, "integrate").is_ok());
        }
        assert!(validate_fields("x", "y", "unknown_kind", "execute").is_err());

        let sha = "a".repeat(64);
        let art = json!({
            "ref_type": "artifact",
            "artifact_id": "art_0123456789abcdef01234567",
            "path": "assets/textures/hero.png",
            "size_bytes": 5242880,
            "sha256": sha,
            "media_type": "image/png"
        });
        assert!(matches_kind(&art, "artifact"));
        assert!(is_valid_output_value(&art));
        assert!(is_reference_value(&art));
        assert!(!matches_kind(&art, "manifest"));

        let bad_art = json!({
            "ref_type": "artifact",
            "artifact_id": "art_1",
            "path": "../escape.png",
            "size_bytes": 10,
            "sha256": sha
        });
        assert!(!matches_kind(&bad_art, "artifact"));

        let mf = json!({
            "ref_type": "manifest",
            "manifest_id": "mf_0123456789abcdef01234567",
            "root_sha256": sha,
            "file_count": 150,
            "total_bytes": 20971520,
            "binary_file_count": 8,
            "sample_paths": ["team.txt", "assets/hero.png"]
        });
        assert!(matches_kind(&mf, "manifest"));
        assert!(is_valid_output_value(&mf));

        let gref = json!({
            "ref_type": "git_ref",
            "commit": "0123456789abcdef0123456789abcdef01234567",
            "branch": "feat/player-movement",
            "repo": "repo",
            "summary": "Implement 2D player movement"
        });
        assert!(matches_kind(&gref, "git_ref"));
        assert!(is_valid_output_value(&gref));

        let bad_gref = json!({
            "ref_type": "git_ref",
            "commit": "not-hex!",
            "branch": "bad branch"
        });
        assert!(!matches_kind(&bad_gref, "git_ref"));
    }

    #[test]
    fn rework_summary_uses_references_and_bounds_large_projects() {
        let sha = "b".repeat(64);
        let sample_paths: Vec<Value> = (0..40)
            .map(|i| json!(format!("scripts/file_{i:02}.gd")))
            .collect();
        let mut outputs = serde_json::Map::new();
        outputs.insert("short_note".into(), json!("初稿"));
        outputs.insert("answer".into(), json!(42));
        outputs.insert(
            "project_snapshot".into(),
            json!({
                "ref_type": "manifest",
                "manifest_id": "mf_1234567890abcdef12345678",
                "root_sha256": sha,
                "file_count": 180,
                "total_bytes": 24_000_000,
                "binary_file_count": 15,
                "sample_paths": sample_paths
            }),
        );
        outputs.insert(
            "feature_branch".into(),
            json!({
                "ref_type": "git_ref",
                "commit": "0123456789abcdef0123456789abcdef01234567",
                "branch": "feat/combat"
            }),
        );
        // Simulate 10 huge text outputs totaling 1 MiB.
        for i in 0..10 {
            outputs.insert(
                format!("big_file_{i}.svg"),
                json!("<svg>".to_owned() + &"x".repeat(100_000)),
            );
        }

        let summary = summarize_rework_submission(
            "修复碰撞体积并替换损坏贴图",
            5,
            &sha,
            &Value::Object(outputs),
        );
        let serialized = summary.to_string();
        assert!(
            serialized.len() < 8192,
            "rework summary must stay compact, got {} bytes",
            serialized.len()
        );
        assert_eq!(summary["reason"], "修复碰撞体积并替换损坏贴图");
        assert_eq!(summary["submission_version"], 5);
        assert_eq!(summary["output_refs"]["short_note"], "初稿");
        assert_eq!(summary["output_refs"]["answer"], 42);
        assert_eq!(
            summary["output_refs"]["project_snapshot"]["manifest_id"],
            "mf_1234567890abcdef12345678"
        );
        assert_eq!(
            summary["output_refs"]["project_snapshot"]["sample_paths"]
                .as_array()
                .unwrap()
                .len(),
            REWORK_MAX_SAMPLE_PATHS
        );
        assert_eq!(
            summary["output_refs"]["feature_branch"]["branch"],
            "feat/combat"
        );
        assert_eq!(
            summary["output_refs"]["big_file_0.svg"]["ref_type"],
            "submission_output"
        );
        assert!(
            summary["output_refs"]["big_file_0.svg"]["omitted_bytes"]
                .as_u64()
                .unwrap()
                > 99_000
        );
    }
}
