//! Per-run context controls. No tool result or employee content is stored on
//! disk or shared between jobs. The checkpoint contains only a digest.
use super::*;
use crate::runtime::prompt_digest;

const SHELL_PAGE: usize = 6000;
const SAVED_BYTES: usize = 2 * 1024 * 1024;

pub(super) fn coordination(
    text: &mut String,
    data: Option<&Value>,
    sid: &str,
    previous: Option<&str>,
    continuing: bool,
) -> Option<String> {
    let snapshot = data?.to_string();
    if !text.contains(&snapshot) {
        return None;
    }
    let key = prompt_digest(&format!("{sid}\0{snapshot}"));
    if continuing && previous == Some(&key) {
        // Only remove the server-generated trailing field. Job progress, including
        // any literal mentions of collaboration data, must remain intact.
        let suffix = format!("\n协作信息更新（仅供参考）：{snapshot}");
        if let Some(progress) = text.strip_suffix(&suffix) {
            text.truncate(progress.len());
            text.push_str("\n协作信息未变。需要完整名单或其他细节时，可用 {\"action\":\"tool\",\"tool\":\"coordination\"} 重新查看。");
        }
    }
    Some(key)
}

#[derive(Default)]
pub(crate) struct Outputs {
    saved: BTreeMap<String, String>,
    order: Vec<String>,
    bytes: usize,
}

impl Outputs {
    pub(crate) fn preview(&mut self, mut reply: Value, request: &Value) -> Value {
        let Some(output) = reply["output"].as_str() else {
            return reply;
        };
        let limit = request["limit"]
            .as_u64()
            .unwrap_or(SHELL_PAGE as u64)
            .clamp(1, 48000) as usize;
        let count = output.chars().count();
        if count <= limit || self.bytes + output.len() > SAVED_BYTES || self.saved.len() >= 256 {
            // Never evict a visible handle or discard output when the buffer fills.
            return reply;
        }
        let head = limit.div_ceil(2);
        let tail = limit - head;
        // A resumed transcript may still refer to previous previews. Never
        // recycle their handles for different output in a later dispatch.
        let id = uuid::Uuid::new_v4().to_string();
        let preview = json!({
            "head":output.chars().take(head).collect::<String>(),
            "tail":output.chars().skip(count-tail).collect::<String>(),
            "tail_offset":count-tail,
            "next_offset":head,
            "total_chars":count,
            "result_id":id,
        });
        self.bytes += output.len();
        let Some(Value::String(full)) = reply.as_object_mut().and_then(|obj| obj.remove("output"))
        else {
            return reply;
        };
        self.order.push(id.clone());
        self.saved.insert(id, full);
        reply["preview"] = preview;
        reply
    }

    pub(crate) fn page(&self, request: &Value) -> Value {
        let saved = request["result_id"]
            .as_str()
            .and_then(|id| self.saved.get(id));
        let Some(content) = saved else {
            return json!({"error":"结果编号不属于本轮或已过期"});
        };
        Self::text_page(content, request)
    }

    // Return exactly the active job's authorized data. Never recover discarded
    // transcripts, a previous job's access grants or hidden server instructions.
    pub(crate) fn recall(&self, request: &Value, task: &str, followup: Option<&str>) -> Value {
        match request["section"].as_str().unwrap_or("task") {
            "task" => Self::text_page(task, request),
            "progress" => Self::text_page(followup.unwrap_or_default(), request),
            "results" => {
                let index: Vec<_> = self
                    .order
                    .iter()
                    .map(|id| {
                        json!({
                            "result_id":id, "total_chars":self.saved[id].chars().count()
                        })
                    })
                    .collect();
                json!({"results":index})
            }
            _ => json!({"error":"section 可选 task、progress 或 results"}),
        }
    }

    fn text_page(content: &str, request: &Value) -> Value {
        let offset = request["offset"].as_u64().unwrap_or(0);
        let count = content.chars().count();
        if offset > count as u64 {
            return json!({"error":"偏移超出输出范围","total_chars":count});
        }
        let offset = offset as usize;
        let limit = request["limit"]
            .as_u64()
            .unwrap_or(SHELL_PAGE as u64)
            .clamp(1, 48000) as usize;
        let end = (offset + limit).min(count);
        json!({"output":content.chars().skip(offset).take(limit).collect::<String>(),
               "offset":offset, "total_chars":count, "next_offset":(end<count).then_some(end)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_pages_the_active_request_without_replaying_history() {
        let mut outputs = Outputs::default();
        let reply = outputs.preview(json!({"output":"x".repeat(10000)}), &json!({}));
        let recall = |request: Value| outputs.recall(&request, "甲乙🙂末", "进度".into());
        assert_eq!(recall(json!({"offset":1,"limit":2}))["output"], "乙🙂");
        assert_eq!(recall(json!({"section":"progress"}))["output"], "进度");
        assert_eq!(
            recall(json!({"section":"results"}))["results"][0]["result_id"],
            reply["preview"]["result_id"]
        );
        assert!(recall(json!({"section":"history"}))["error"].is_string());
    }

    #[test]
    fn identical_coordination_is_recoverable_only_in_the_confirmed_session() {
        let data = json!({"colleagues":[{"name":"甲"}],"support":[]});
        let mut initial = format!("任务\n协作信息（仅供参考）：{data}");
        let key = coordination(&mut initial, Some(&data), "one", None, false).unwrap();
        let follow = format!("进度 {data}\n协作信息更新（仅供参考）：{data}");
        for (session, resumed) in [("two", true), ("one", false)] {
            let mut text = follow.clone();
            coordination(&mut text, Some(&data), session, Some(&key), resumed);
            assert_eq!(text, follow);
        }
        let mut text = follow.clone();
        coordination(&mut text, Some(&data), "one", Some(&key), true);
        assert!(text.starts_with(&format!("进度 {data}\n")));
        assert!(text.contains("coordination"));
        assert!(!text.contains("协作信息更新"));
        let changed = json!({"colleagues":[]});
        let mut fresh = format!("进度\n协作信息更新（仅供参考）：{changed}");
        assert_ne!(
            coordination(&mut fresh, Some(&changed), "one", Some(&key), true),
            Some(key)
        );
        assert!(fresh.contains(&changed.to_string()));
    }

    #[test]
    fn shell_preview_keeps_exit_status_and_exact_unicode_without_rerunning() {
        let mut outputs = Outputs::default();
        let s = "甲🌱B\n".repeat(4100);
        let original = json!({"exit":1,"truncated":true,"output":s});
        let short = outputs.preview(original.clone(), &json!({}));
        assert_eq!(short["exit"], 1);
        assert_eq!(short["truncated"], true);
        assert!(short.get("output").is_none());
        assert_eq!(short["preview"]["next_offset"], 3000);
        assert_eq!(short["preview"]["tail_offset"], 13400);
        let mut page = json!({"result_id":short["preview"]["result_id"],"offset":0});
        let mut reconstructed = String::new();
        loop {
            let part = outputs.page(&page);
            reconstructed.push_str(part["output"].as_str().unwrap());
            if part["next_offset"].is_null() {
                break;
            }
            page["offset"] = part["next_offset"].clone();
        }
        assert_eq!(reconstructed, s);
        assert!(Outputs::default().page(&page)["error"].is_string());
        assert_eq!(
            outputs.preview(original.clone(), &json!({"limit":48000})),
            original
        );
        outputs.bytes = SAVED_BYTES;
        assert_eq!(outputs.preview(original.clone(), &json!({})), original);
        assert!(outputs.page(&page)["output"].is_string());
    }

    #[test]
    fn old_result_handles_never_resolve_to_another_turns_output() {
        let mut old = Outputs::default();
        let mut new = Outputs::default();
        let request = json!({"limit":1});
        let before = old.preview(json!({"output":"first"}), &request);
        let after = new.preview(json!({"output":"second"}), &request);
        let old_id = &before["preview"]["result_id"];
        let new_id = &after["preview"]["result_id"];
        assert!(uuid::Uuid::parse_str(new_id.as_str().unwrap()).is_ok());
        assert_ne!(old_id, new_id);
        assert!(new.page(&json!({"result_id":old_id}))["error"].is_string());
        assert!(new.page(&json!({"result_id":1}))["error"].is_string());
        assert_eq!(new.page(&json!({"result_id":new_id}))["output"], "second");
    }
}
