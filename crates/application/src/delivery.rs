use crate::task::{Result, TaskError};
use ai_company_domain::{
    identity::TaskId,
    task::{Participant, Task},
    EmploymentId,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
pub type Outputs = std::collections::BTreeMap<String, Value>;

pub const VALID_BINDING_KINDS: &[&str] = &["integer", "text", "artifact", "git_ref", "manifest"];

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
            "sample_paths": ["project.godot", "assets/hero.png"]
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
}
