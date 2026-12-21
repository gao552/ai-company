//! The caller binds the active employment. A node survives edits and renames.
use crate::memory::Result;
use ai_company_domain::EmploymentId;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Relation {
    Contains,
    Related,
    Supports,
    Contradicts,
}

impl Relation {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::Related => "related",
            Self::Supports => "supports",
            Self::Contradicts => "contradicts",
        }
    }
}

#[derive(Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EvidencePart {
    #[default]
    Metadata,
    Text,
    Original,
    Receipt,
    Snapshot,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Knowledge {
    CreateTopic {
        title: String,
        #[serde(default)]
        content: String,
    },
    SaveKnowledge {
        title: String,
        content: String,
        #[serde(default)]
        evidence: Vec<Uuid>,
    },
    ReviseKnowledge {
        id: Uuid,
        expected: i32,
        title: String,
        content: String,
        evidence: Option<Vec<Uuid>>,
    },
    AttachEvidence {
        id: Uuid,
        expected: i32,
        record: Uuid,
    },
    ArchiveKnowledge {
        id: Uuid,
        expected: i32,
    },
    LinkKnowledge {
        source: Uuid,
        target: Uuid,
        relation: Relation,
        #[serde(default)]
        description: String,
    },
    UnlinkKnowledge {
        source: Uuid,
        target: Uuid,
        relation: Relation,
    },
    Search {
        #[serde(default)]
        query: String,
        #[serde(default)]
        offset: u32,
    },
    ReadKnowledge {
        id: Uuid,
        version: Option<i32>,
        #[serde(default)]
        offset: u32,
    },
    ListEvidence {
        request: Option<Uuid>,
        #[serde(default)]
        offset: u32,
    },
    ReadEvidence {
        record: Uuid,
        #[serde(default)]
        part: EvidencePart,
        #[serde(default)]
        offset: u32,
    },
}

impl Knowledge {
    pub fn keep_context(&self, previous: &Value, memo: Option<String>, result: &mut Value) {
        let mut recent = previous["recent"].as_array().cloned().unwrap_or_default();
        let mut entry = json!(self);
        entry.as_object_mut().unwrap().retain(|key, _| {
            matches!(
                key.as_str(),
                "op" | "id"
                    | "query"
                    | "record"
                    | "source"
                    | "target"
                    | "relation"
                    | "part"
                    | "title"
                    | "offset"
            )
        });
        for key in ["id", "version", "error"] {
            if !result[key].is_null() {
                entry[key] = result[key].clone();
            }
        }
        if let Some(items) = result["items"].as_array() {
            entry["items"] = json!(items.len());
            entry["records"] = json!(result["evidence"]["items"].as_array().map_or(0, Vec::len));
        }
        // A new model turn cannot see the previous page. Retain small excerpts of
        // explicitly opened texts while comparing sources, never the search hits.
        if let (Some(last), Some(text)) = (recent.last_mut(), previous["text"].as_str()) {
            if last["part"] == "text" {
                last["excerpt"] = json!(text.chars().take(480).collect::<String>());
                last["truncated"] =
                    json!(previous["next_offset"].is_number() || text.chars().nth(480).is_some());
            }
        }
        if entry["record"].is_string() {
            recent.retain(|r| {
                r["record"] != entry["record"]
                    || r["part"] != entry["part"]
                    || r["offset"] != entry["offset"]
            });
        }
        recent.push(entry);
        result["recent"] = json!(&recent[recent.len().saturating_sub(6)..]);
        result["memo"] = memo
            .map(Value::String)
            .unwrap_or_else(|| previous["memo"].clone());
    }

    pub fn valid(&self) -> bool {
        let text = |s: &str, max| !s.contains('\0') && s.chars().count() <= max;
        let title_ok = |s: &str| !s.trim().is_empty() && text(s, 500);
        let content_ok = |s: &str| !s.trim().is_empty() && text(s, 8000);
        let edit = |v: i32| (1..i32::MAX).contains(&v);
        match self {
            Self::CreateTopic { title, content } => title_ok(title) && text(content, 8000),
            Self::SaveKnowledge { title, content, .. } => title_ok(title) && content_ok(content),
            Self::ReviseKnowledge {
                title,
                content,
                expected,
                ..
            } => edit(*expected) && title_ok(title) && content_ok(content),
            Self::ArchiveKnowledge { expected, .. } | Self::AttachEvidence { expected, .. } => {
                edit(*expected)
            }
            Self::LinkKnowledge {
                source,
                target,
                description,
                ..
            } => source != target && text(description, 500),
            Self::UnlinkKnowledge { source, target, .. } => source != target,
            Self::ReadKnowledge { version, .. } => version.is_none_or(|v| v > 0),
            Self::Search { query, .. } => text(query, 200),
            Self::ListEvidence { .. } | Self::ReadEvidence { .. } => true,
        }
    }
}

#[async_trait]
pub trait KnowledgeStore: Sync {
    async fn knowledge(&self, actor: EmploymentId, command: &Knowledge) -> Result<Value>;
}

pub const GUIDE: &str = r#" 可选私有知识操作 {"action":"knowledge","request":{"op":"search","query":"关键词"},"progress":"公开进度"}，最新结果见 coordination.knowledge。每轮为新会话。连续操作时 recent 列出已完成的操作、标识及本人打开的资料片段，truncated 表示片段不完整。需要跨步使用的要点可在 request 外写 memo（私有，最多800字，省略则保留），换其他动作时清空。request 每次一项，以下为 op 和字段，括号内可选。search (query,offset) 按字面匹配，items 为个人条目，evidence.items 为培训档案，空查询浏览目录。read_knowledge id (version,offset)，create_topic title (content)，save_knowledge title content (evidence 依据UUID数组)，revise_knowledge id expected title content (evidence，省略沿用)，attach_evidence id expected record，archive_knowledge id expected，expected 为当前版本。link_knowledge source target relation (description)，unlink_knowledge source target relation，关系为 contains/related/supports/contradicts。list_evidence (request 招聘申请UUID,offset)，read_evidence record (part,offset)，part 默认 metadata，查资料正文可用 {"op":"read_evidence","record":"资料的record UUID","part":"text"}，original 返回原始字节的十六进制，练习可读 receipt/snapshot。知识可独立保存，无需复盘。私有内容不要写入公开进度。"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparing_sources_keeps_bounded_excerpts_but_not_search_results() {
        let read = Knowledge::ReadEvidence {
            record: Uuid::new_v4(),
            part: EvidencePart::Text,
            offset: 0,
        };
        let search = Knowledge::Search {
            query: "反馈".into(),
            offset: 0,
        };
        let mut first = json!({"text":"甲".repeat(500)});
        read.keep_context(&Value::Null, Some("私有提醒".into()), &mut first);
        let mut hits = json!({"items":[{"content":"搜索命中正文"}]});
        search.keep_context(&first, None, &mut hits);
        assert_eq!(hits["recent"][0]["excerpt"], "甲".repeat(480));
        assert_eq!(hits["recent"][0]["truncated"], true);
        let mut second = json!({"text":"同一份原文"});
        read.keep_context(&hits, None, &mut second);
        assert_eq!(second["memo"], "私有提醒");
        assert_eq!(second["recent"].as_array().unwrap().len(), 2);
        assert!(!second.to_string().contains("搜索命中正文"));
    }
}
