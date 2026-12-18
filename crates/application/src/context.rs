//! Task-bound inputs. Only a human can select a source revision. Delegates
//! select from the parent snapshot, with no lookup by global document ID.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use uuid::Uuid;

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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskBrief {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    pub refs: Vec<String>,
    pub outputs: Vec<String>,
    #[serde(default)]
    pub checks: Vec<Criterion>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolvedBrief {
    pub source: Source,
    pub inputs: Vec<Fragment>,
    pub outputs: Vec<String>,
    pub checks: Vec<Criterion>,
}

impl ResolvedBrief {
    // Limit text introduced by the planner. The original inputs never count
    // against this allowance and are never truncated.
    pub fn validate_scope(
        &self,
        objective: &str,
        criteria: &str,
        available: &[Fragment],
    ) -> Result<(), &'static str> {
        let additions: Vec<_> = [objective, criteria]
            .into_iter()
            .chain(self.outputs.iter().map(String::as_str))
            .chain(self.checks.iter().map(|c| c.text.as_str()))
            .collect();
        if additions.iter().map(|t| t.chars().count()).sum::<usize>() > 2048 {
            return Err("目标、交付项和补充验收条件合计不能超过 2048 个字符，请引用原文。");
        }
        for f in available {
            if !self.inputs.contains(f) && additions.iter().any(|s| s.contains(&f.text)) {
                return Err("不能在工作说明中复制未选择的需求片段。");
            }
        }
        Ok(())
    }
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
            || self.checks.iter().any(|c| c.text.trim().is_empty())
        {
            return Err("需求引用与交付项须非空且不重复，验收条件不能为空。");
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
        })
    }
}

pub fn child_brief(
    parent: Option<&ResolvedBrief>,
    child: Option<&TaskBrief>,
) -> Result<Option<ResolvedBrief>, &'static str> {
    match (parent, child) {
        (None, None) => Ok(None),
        (Some(p), Some(c)) if c.source.is_none() => c.resolve(&p.source, &p.inputs).map(Some),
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
    delivery_keys: Option<Vec<String>>,
    #[serde(default)]
    #[allow(dead_code)]
    output_kinds: Option<std::collections::BTreeMap<String, String>>,
}

pub struct ModelInput {
    pub system: &'static str,
    pub user: String,
}

impl ContextBuilder {
    pub fn model_input(job: &crate::runtime::Job) -> Option<ModelInput> {
        if job.purpose != "execute" {
            return None;
        }
        let snapshot = serde_json::from_str::<ExecutionSnapshot>(&job.prompt).ok()?;
        let mut user = snapshot.work_prompt;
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
                r#"独立完成任务并自检。交付文件用交付项原名作为相对路径，系统仅提交同名文件。所有非文件交付项都必须在最终 JSON 的 outputs 中按原名填写文本或整数，包括要求交付的说明。progress 只写进度摘要，不能替代交付项。返回格式 {"progress":"已完成","outputs":{"交付项原名":"实际内容"}}，草稿不用提交。确实缺少必要输入且无法继续时，返回 {"action":"block","progress":"需要负责人解决的具体问题"}，无需轮询。"#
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
        };
        let prompt = ContextBuilder::execution("独立构图", "符合描述", &brief);
        assert!(prompt.contains(&text) && prompt.contains("图像清晰"));
        assert!(!prompt.contains("十五组"));
    }
}
