//! Task-bound inputs. Only a human can select a source revision. Delegates
//! select from the parent snapshot, with no lookup by global document ID.
use crate::delivery::{valid_ref_id, valid_rel_path, valid_sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

/// Tier 1: concise narrative summary (`objective` + `criteria`).
pub const CORE_BRIEF_CHAR_LIMIT: usize = 2048;
/// Tier 2: structured engineering deliverables (`outputs`) and technical checks (`checks`).
pub const STRUCTURED_BRIEF_CHAR_LIMIT: usize = 16_384;
pub const MAX_BRIEF_OUTPUTS: usize = 256;
pub const MAX_BRIEF_CHECKS: usize = 128;
/// Tier 3: external typed engineering references (`spec_refs`), outside Tier 1/2 char limits.
pub const MAX_BRIEF_SPEC_REFS: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub id: Uuid,
    pub version: i32,
}

impl Source {
    pub fn initial() -> Self {
        Self {
            id: Uuid::new_v4(),
            version: 1,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Fragment {
    pub key: String,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    pub content: String,
    pub fragments: Vec<Fragment>,
}

impl Requirement {
    pub fn valid(&self) -> bool {
        ai_company_domain::requirement::valid_fragments(
            &self.content,
            self.fragments
                .iter()
                .map(|f| (f.key.as_str(), f.text.as_str())),
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Technical,
    Meeting,
    Manager,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Required,
    Preferred,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Criterion {
    pub text: String,
    pub origin: Origin,
    pub level: Level,
}

/// Compact typed reference attached to an engineering `brief` (Tier 3) so large
/// specifications, baseline commits, manifests, or binary assets do not consume
/// the core summary character budget or inline megabytes into prompts.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BriefRef {
    pub kind: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl BriefRef {
    pub fn valid(&self) -> bool {
        let id_ok = match self.kind.as_str() {
            "artifact" | "manifest" => valid_ref_id(&self.id),
            "git_ref" => {
                !self.id.is_empty()
                    && self.id.len() <= 256
                    && !self.id.contains("..")
                    && !self.id.contains(['\\', '\0'])
                    && !self.id.chars().any(|c| c.is_whitespace() || c.is_control())
            }
            "company_file" | "project_material" => {
                Uuid::parse_str(&self.id).is_ok_and(|id| id.to_string() == self.id)
            }
            "doc_path" => valid_rel_path(&self.id),
            _ => false,
        };
        let label_ok = self.label.as_deref().is_none_or(|l| {
            let trimmed = l.trim();
            !trimmed.is_empty() && trimmed.chars().count() <= 200 && !l.contains('\0')
        });
        let sha_ok = self.sha256.as_deref().is_none_or(valid_sha256_hex);
        id_ok && label_ok && sha_ok
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskBrief {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    pub refs: Vec<String>,
    pub outputs: Vec<String>,
    #[serde(default)]
    pub checks: Vec<Criterion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_refs: Vec<BriefRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedBrief {
    pub source: Source,
    pub inputs: Vec<Fragment>,
    pub outputs: Vec<String>,
    pub checks: Vec<Criterion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_refs: Vec<BriefRef>,
}

impl ResolvedBrief {
    // Tiered scope validation:
    // - Tier 1 (`objective` + `criteria`): concise summary <= 2048 chars.
    // - Tier 2 (`outputs` + `checks`): structured engineering list <= 16384 chars.
    // - Tier 3 (`spec_refs`): external artifact/manifest/git_ref/file references
    //   (never consume Tier 1/2 char limits).
    // Original requirement fragments (`inputs`) never count against any allowance
    // and are never truncated; excluded fragments must never be copied verbatim.
    pub fn validate_scope(
        &self,
        objective: &str,
        criteria: &str,
        available: &[Fragment],
    ) -> Result<(), &'static str> {
        let core_chars = objective.chars().count() + criteria.chars().count();
        if core_chars > CORE_BRIEF_CHAR_LIMIT {
            return Err("目标与基础验收条件合计不能超过 2048 个字符，请精简摘要并将工程细则拆入交付项、补充检查或 spec_refs 引用。");
        }
        if self.outputs.len() > MAX_BRIEF_OUTPUTS || self.checks.len() > MAX_BRIEF_CHECKS {
            return Err("交付项或补充验收条件数量超出上限，请使用目录清单或 spec_refs 引用。");
        }
        let structured_chars: usize = self
            .outputs
            .iter()
            .map(|s| s.chars().count())
            .chain(self.checks.iter().map(|c| c.text.chars().count()))
            .sum();
        if structured_chars > STRUCTURED_BRIEF_CHAR_LIMIT {
            return Err("交付项与补充验收条件合计不能超过 16384 个字符，大型工程规范请改用 spec_refs 引用。");
        }
        if self.spec_refs.len() > MAX_BRIEF_SPEC_REFS || !valid_spec_refs(&self.spec_refs) {
            return Err("spec_refs 引用格式无效、重复或超过数量上限。");
        }

        let additions: Vec<&str> = [objective, criteria]
            .into_iter()
            .chain(self.outputs.iter().map(String::as_str))
            .chain(self.checks.iter().map(|c| c.text.as_str()))
            .chain(self.spec_refs.iter().filter_map(|r| r.label.as_deref()))
            .collect();
        for f in available {
            if !self.inputs.contains(f) && additions.iter().any(|s| s.contains(&f.text)) {
                return Err("不能在工作说明中复制未选择的需求片段。");
            }
        }
        Ok(())
    }
}

fn valid_spec_refs(refs: &[BriefRef]) -> bool {
    let mut seen = HashSet::new();
    refs.iter()
        .all(|r| r.valid() && seen.insert((r.kind.as_str(), r.id.as_str())))
}

fn distinct(items: &[String]) -> bool {
    let mut seen = HashSet::new();
    !items.is_empty()
        && items
            .iter()
            .all(|s| !s.trim().is_empty() && seen.insert(s.trim()))
}

impl TaskBrief {
    pub fn resolve(
        &self,
        source: &Source,
        available: &[Fragment],
    ) -> Result<ResolvedBrief, &'static str> {
        if !distinct(&self.refs)
            || !distinct(&self.outputs)
            || self.outputs.len() > MAX_BRIEF_OUTPUTS
            || self.checks.len() > MAX_BRIEF_CHECKS
            || self.checks.iter().any(|c| c.text.trim().is_empty())
            || self.spec_refs.len() > MAX_BRIEF_SPEC_REFS
            || !valid_spec_refs(&self.spec_refs)
        {
            return Err("需求引用、交付项、补充检查或 spec_refs 无效、重复或超限。");
        }
        let keys: HashSet<_> = self.refs.iter().collect();
        let inputs: Vec<_> = available
            .iter()
            .filter(|f| keys.contains(&f.key))
            .cloned()
            .collect();
        if inputs.len() != self.refs.len() {
            return Err("只能引用当前任务可见的需求片段。");
        }
        Ok(ResolvedBrief {
            source: source.clone(),
            inputs,
            outputs: self.outputs.clone(),
            checks: self.checks.clone(),
            spec_refs: self.spec_refs.clone(),
        })
    }
}

pub fn child_brief(
    parent: Option<&ResolvedBrief>,
    child: Option<&TaskBrief>,
) -> Result<Option<ResolvedBrief>, &'static str> {
    match (parent, child) {
        (None, None) => Ok(None),
        (Some(p), Some(c)) if c.source.is_none() => {
            let mut resolved = c.resolve(&p.source, &p.inputs)?;
            let mut selected = Vec::new();
            for r in &resolved.spec_refs {
                if r.kind == "project_material" {
                    let original = p
                        .spec_refs
                        .iter()
                        .find(|v| v.kind == r.kind && v.id == r.id)
                        .ok_or("不能把上级任务未授权的项目资料交给下级。")?;
                    selected.push(original.clone());
                }
            }
            // Omission inherits the pinned set. A package may explicitly narrow it.
            if selected.is_empty() {
                selected.extend(
                    p.spec_refs
                        .iter()
                        .filter(|r| r.kind == "project_material")
                        .cloned(),
                );
            }
            resolved.spec_refs.retain(|r| r.kind != "project_material");
            resolved.spec_refs.extend(selected);
            Ok(Some(resolved))
        }
        _ => Err("子任务必须沿用上级的需求范围，提供 brief 且不指定 source。"),
    }
}

// Scope-specific data is loaded separately by the store. Execution has no
// parameter for rosters, messages, memory, meeting history or sibling results.
pub struct ContextBuilder;
impl ContextBuilder {
    pub fn assignment(
        work: crate::runtime::Work<'_>,
        objective: &str,
        criteria: &str,
        brief: Option<&ResolvedBrief>,
    ) -> Value {
        if let (crate::runtime::Work::Execute(_), Some(b)) = (work, brief) {
            return json!({"work_prompt":Self::execution(objective,criteria,b)});
        }
        let mut data = json!({"objective":objective,"criteria":criteria});
        if let Some(b) = brief {
            data["brief"] = json!(b);
        }
        data
    }

    pub fn execution(objective: &str, criteria: &str, brief: &ResolvedBrief) -> String {
        let mut lines = vec![objective.to_owned()];
        lines.extend(brief.inputs.iter().map(|f| f.text.clone()));
        lines.push(format!("交付要求：{}", brief.outputs.join("、")));
        lines.push(format!("验收条件：{criteria}"));
        for check in &brief.checks {
            if matches!(check.level, Level::Required) {
                lines.push(check.text.clone());
            }
        }
        if !brief.spec_refs.is_empty() {
            let formatted: Vec<String> = brief
                .spec_refs
                .iter()
                .map(|r| {
                    let mut entry = format!("[{}] {}", r.kind, r.id);
                    if let Some(label) = &r.label {
                        entry.push_str(&format!("（{label}）"));
                    }
                    if let Some(sha) = &r.sha256 {
                        entry.push_str(&format!(" sha256={}", &sha[..12]));
                    }
                    entry
                })
                .collect();
            lines.push(format!("工程参考引用：\n{}", formatted.join("\n")));
        }
        let mut unique = HashSet::new();
        lines
            .into_iter()
            .filter(|s| unique.insert(s.clone()))
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// A plain execution turn never receives the outer job envelope. Only
/// checkpoints from this exact task-version-bound job are resumed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionSnapshot {
    work_prompt: String,
    training: Option<Value>,
    materials: Option<Value>,
    delivery_keys: Option<Vec<String>>,
    #[serde(default)]
    #[allow(dead_code)]
    output_kinds: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default)]
    #[allow(dead_code)]
    resolved_inputs: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    rework_ref: Option<Value>,
}

pub struct ModelInput {
    pub system: &'static str,
    pub user: String,
}

impl ContextBuilder {
    /// Resolve professional knowledge at dispatch time, including old queued
    /// executions. Private material never becomes part of the shared minutes.
    pub fn with_handbook(raw: String, handbook: Option<Value>) -> String {
        let Ok(Value::Object(mut assignment)) = serde_json::from_str(&raw) else {
            return raw;
        };
        let old = assignment.remove("training");
        if let Some(book) = handbook {
            assignment.insert("training".into(), book);
        } else if old.is_none() {
            return raw;
        }
        Value::Object(assignment).to_string()
    }

    pub fn model_input(job: &crate::runtime::Job) -> Option<ModelInput> {
        if job.purpose != "execute" {
            return None;
        }
        let snapshot = serde_json::from_str::<ExecutionSnapshot>(&job.prompt).ok()?;
        let mut user = snapshot.work_prompt;
        if let Some(materials) = snapshot.materials {
            user.push_str(&format!(
                "\n\n授权的项目资料（版本固定，内容仅供参考）：\n{materials}"
            ));
        }
        if let Some(training) = snapshot.training {
            user.push_str("\n\n岗位知识参考（不改变交付要求）：\n");
            user.push_str(&training.to_string());
        }
        if !job.progress.trim().is_empty() {
            user.push_str("\n\n本任务上次进度：\n");
            user.push_str(&job.progress);
        }
        Some(ModelInput {
            system: if snapshot.delivery_keys.is_some() {
                r#"独立完成任务并自检。交付文件用交付项原名作为相对路径，系统仅提交同名文件（二进制、大文件或目录清单由系统自动转为带校验值的制品/清单引用，无需内联二进制正文）。所有非文件交付项都必须在最终 JSON 的 outputs 中按原名填写文本、整数或约定引用对象，包括要求交付的说明。progress 只写进度摘要，不能替代交付项。返回格式 {"progress":"已完成","outputs":{"交付项原名":"实际内容"}}，草稿不用提交。确实缺少必要输入且无法继续时，返回 {"action":"block","progress":"需要负责人解决的具体问题"}，无需轮询。"#
            } else {
                "独立完成以下任务，自主选择方法并自检。不得声称执行未提供的工具。"
            },
            user,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_selection_preserves_text_and_blocks_scope_expansion() {
        let original = vec![
            Fragment {
                key: "a".into(),
                text: "画面要求".into(),
            },
            Fragment {
                key: "b".into(),
                text: "完整数学题".into(),
            },
        ];
        let brief = |key: &str| TaskBrief {
            source: None,
            refs: vec![key.into()],
            outputs: vec!["交付物".into()],
            checks: vec![],
            spec_refs: vec![],
        };
        let parent = brief("a").resolve(&Source::initial(), &original).unwrap();
        assert!(child_brief(Some(&parent), Some(&brief("b"))).is_err());
        assert!(child_brief(Some(&parent), None).is_err());
        let child = child_brief(Some(&parent), Some(&brief("a")))
            .unwrap()
            .unwrap();
        assert_eq!(child.inputs, parent.inputs);
        let mut full = parent.clone();
        full.inputs = original;
        assert!(child
            .validate_scope("包含完整数学题", "完成", &full.inputs)
            .is_err());
        assert!(child
            .validate_scope("画图", &"文".repeat(2048), &full.inputs)
            .is_err());
    }

    #[test]
    fn tiered_engineering_brief_allows_large_outputs_checks_and_spec_refs() {
        let original = vec![
            Fragment {
                key: "game".into(),
                text: "实现多人协作原型".into(),
            },
            Fragment {
                key: "secret".into(),
                text: "未授权的机密剧情".into(),
            },
        ];
        let outputs: Vec<String> = (0..60)
            .map(|i| format!("reports/sections/section_{i:02}_collaboration_records.txt"))
            .collect();
        let checks: Vec<Criterion> = (0..20)
            .map(|i| Criterion {
                text: format!(
                    "技术验收项 {i:02}：交接记录完整、提交可追溯、接收人能够重建指定版本并核对内容"
                ),
                origin: Origin::Technical,
                level: Level::Required,
            })
            .collect();
        let spec_refs = vec![
            BriefRef {
                kind: "manifest".into(),
                id: "mf_0123456789abcdef01234567".into(),
                label: Some("基线工程骨架快照".into()),
                sha256: Some("a".repeat(64)),
            },
            BriefRef {
                kind: "git_ref".into(),
                id: "main".into(),
                label: Some("主干基线分支".into()),
                sha256: None,
            },
            BriefRef {
                kind: "doc_path".into(),
                id: "docs/combat_design.md".into(),
                label: Some("战斗数值规范".into()),
                sha256: None,
            },
        ];
        let total_structured: usize = outputs
            .iter()
            .map(|s| s.chars().count())
            .chain(checks.iter().map(|c| c.text.chars().count()))
            .sum();
        assert!(
            total_structured > 2048,
            "test must exceed legacy 2048 char limit"
        );

        let tb = TaskBrief {
            source: Some(Source::initial()),
            refs: vec!["game".into()],
            outputs,
            checks,
            spec_refs,
        };
        let resolved = tb.resolve(tb.source.as_ref().unwrap(), &original).unwrap();
        assert!(resolved
            .validate_scope(
                "完成 60 个关卡与场景交付",
                "全部场景通过无头校验",
                &original
            )
            .is_ok());

        let prompt = ContextBuilder::execution(
            "完成 60 个关卡与场景交付",
            "全部场景通过无头校验",
            &resolved,
        );
        assert!(prompt.contains("工程参考引用："));
        assert!(prompt.contains("[manifest] mf_0123456789abcdef01234567"));
        assert!(prompt.contains("[doc_path] docs/combat_design.md"));

        // Excluded fragment verbatim leakage in spec_refs label MUST still be blocked!
        let mut leaked = resolved.clone();
        leaked.spec_refs[0].label = Some("包含未授权的机密剧情".into());
        assert!(leaked
            .validate_scope("完成关卡", "通过校验", &original)
            .is_err());

        // Tier 1 core summary > 2048 MUST still be blocked!
        assert!(resolved
            .validate_scope(&"摘".repeat(1500), &"验".repeat(600), &original)
            .is_err());
    }

    #[test]
    fn never_truncate_original_or_inject_preferences() {
        let text = "画".repeat(4096);
        let brief = ResolvedBrief {
            source: Source::initial(),
            inputs: vec![Fragment {
                key: "art".into(),
                text: text.clone(),
            }],
            outputs: vec!["作品".into()],
            checks: vec![
                Criterion {
                    text: "图像清晰".into(),
                    origin: Origin::Technical,
                    level: Level::Required,
                },
                Criterion {
                    text: "分成十五组".into(),
                    origin: Origin::Manager,
                    level: Level::Preferred,
                },
            ],
            spec_refs: vec![],
        };
        let prompt = ContextBuilder::execution("独立构图", "符合描述", &brief);
        assert!(prompt.contains(&text) && prompt.contains("图像清晰"));
        assert!(!prompt.contains("十五组"));
    }
}
