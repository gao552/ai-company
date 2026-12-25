//! Decode one model response. Only an explicit tool response can enter the
//! tool loop. All other objects must pass the application's job-specific checks.
use serde_json::{Map, Value};

const START: &str = "<｜DSML｜ calls>";
const END: &str = "</｜DSML｜ calls>";
const INVOKE: &str = "<｜DSML｜ invoke name=\"";
const ENDCALL: &str = "</｜DSML｜ invoke>";
const ARG: &str = "<｜DSML｜ parameter name=\"";
const ENDARG: &str = "</｜DSML｜ parameter>";
const STRAY_END: &str = "</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>";

fn arguments(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "list" | "read" => &["path", "offset", "limit"],
        "read_image" => &["path", "paths", "question", "refresh"],
        "write" => &["path", "content", "append"],
        "edit" => &["path", "old", "new"],
        "shell" => &["command", "timeout", "limit"],
        "result" => &["result_id", "offset", "limit"],
        "read_context" => &["section", "offset", "limit"],
        "coordination" => &[],
        _ => return None,
    })
}

fn normalize(invocation: &str, mut fields: Map<String, Value>) -> Option<Value> {
    let action = fields.remove("action");
    let tool = fields.remove("tool");
    let action = match action.as_ref() {
        Some(v) => Some(v.as_str()?),
        None => None,
    };
    let tool = match tool.as_ref() {
        Some(v) => Some(v.as_str()?),
        None => None,
    };
    let name = match (invocation, action, tool) {
        ("tool", None | Some("tool"), Some(n)) => n,
        ("tool", Some(n), None) => n,
        (n, None, None) => n,
        (n, Some("tool"), None) => n,
        _ => return None,
    };
    let allowed = arguments(name)?;
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return None;
    }
    if name == "shell"
        && !fields
            .get("command")?
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return None;
    }
    fields.insert("action".into(), Value::String("tool".into()));
    fields.insert("tool".into(), Value::String(name.to_owned()));
    Some(Value::Object(fields))
}

fn parse_tagged(text: &str) -> Option<Value> {
    let mut body = text
        .strip_prefix(START)?
        .strip_suffix(END)?
        .trim()
        .strip_prefix(INVOKE)?
        .strip_suffix(ENDCALL)?
        .trim_end();
    let mut fields = Map::new();
    // Some provider versions encode the action itself as the invocation
    // name and terminate that first scalar with a parameter end marker.
    let compact = "action\" string=\"true\">tool</｜DSML｜ parameter>";
    let invocation = if let Some(next) = body.strip_prefix(compact) {
        fields.insert("action".into(), Value::String("tool".into()));
        body = next.trim_start();
        "tool"
    } else {
        let (name, rest) = body.split_once("\">")?;
        if name != "tool" && arguments(name).is_none() {
            return None;
        }
        body = rest.trim_start();
        name
    };
    while !body.is_empty() {
        let (key, rest) = body.strip_prefix(ARG)?.split_once("\" string=\"")?;
        if key.is_empty()
            || key.len() > 48
            || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || fields.len() >= 32
            || fields.contains_key(key)
        {
            return None;
        }
        let (kind, rest) = rest.split_once("\">")?;
        let (val, more) = rest.split_once(ENDARG)?;
        if val.contains("<｜DSML｜") || val.contains("</｜DSML｜") || val.contains('\0') {
            return None;
        }
        let v = match kind {
            "true" => Value::String(val.to_owned()),
            "false" => serde_json::from_str(val).ok()?,
            _ => return None,
        };
        fields.insert(key.to_owned(), v);
        body = more.trim_start();
    }
    // A provider may wrap an explicit coordination request in its generic
    // "tool" invocation. Preserve the action and typed parameters verbatim.
    // Never infer a recipient, repair a broken tag or turn it into a tool.
    if invocation == "tool" {
        let allowed: &[&str] = match fields.get("action").and_then(Value::as_str) {
            Some("request_support") => &[
                "action",
                "topic",
                "minutes",
                "recipients",
                "materials",
                "progress",
            ],
            Some("open_study") => &["action", "question", "resume"],
            Some("study") => &["action", "request", "memo", "parent"],
            Some("open_knowledge") => &["action", "question"],
            Some("knowledge") => &["action", "request", "memo"],
            Some("finish_knowledge" | "finish_study") => &["action", "takeaway"],
            Some("request_help" | "request_input") => &["action", "request", "progress"],
            Some("request_input_review") => &[
                "action",
                "source",
                "submission",
                "output",
                "question",
                "progress",
            ],
            Some("request_access") => &["action", "kind", "request", "progress"],
            Some("forward_inputs") => &["action", "task_id", "inputs", "progress"],
            Some("show_progress") => &["action", "outputs", "progress"],
            Some("request_inspection") => &["action", "outputs", "question", "progress"],
            Some("inspect_work") => &["action", "task_id", "snapshot", "progress"],
            Some("list_inspections") => &["action", "offset", "progress"],
            Some("inspection_feedback") => &["action", "snapshot", "feedback", "progress"],
            Some("read_project_goal") => &["action", "source", "progress"],
            Some("update_introduction") => &["action", "introduction", "expected", "progress"],
            Some("recall_team") => &["action", "query", "employee", "offset", "progress"],
            Some("remember_colleague") => &["action", "employee", "expected", "note", "progress"],
            _ => return normalize(invocation, fields),
        };
        if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
            return None;
        }
        return Some(Value::Object(fields));
    }
    normalize(invocation, fields)
}

// The envelope and any explicit argument object are both control data.
// Reject duplicates before serde_json could silently keep the last command.
fn single_object(text: &str) -> Option<Value> {
    use serde::de::{DeserializeSeed, Deserializer, Error, MapAccess, Visitor};
    struct SingleObject;
    impl<'de> DeserializeSeed<'de> for SingleObject {
        type Value = Value;
        fn deserialize<D: Deserializer<'de>>(self, de: D) -> Result<Value, D::Error> {
            de.deserialize_map(self)
        }
    }
    impl<'de> Visitor<'de> for SingleObject {
        type Value = Value;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("one object with distinct fields")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            let mut fields = Map::new();
            while let Some(key) = map.next_key::<String>()? {
                if fields.contains_key(&key) {
                    return Err(A::Error::custom("duplicate field"));
                }
                let value = if matches!(key.as_str(), "params" | "arguments") {
                    map.next_value_seed(SingleObject)?
                } else {
                    map.next_value()?
                };
                fields.insert(key, value);
            }
            Ok(Value::Object(fields))
        }
    }
    let mut de = serde_json::Deserializer::from_str(text);
    let obj = de.deserialize_map(SingleObject).ok()?;
    de.end().ok()?;
    Some(obj)
}

/// Recognize only whole envelopes. A quoted example, a mixed final answer,
/// an unknown native method or a batch must never trigger an operation.
pub fn decode(raw: &str) -> Option<Value> {
    let text = raw.trim();
    if text.len() > 4 * 1024 * 1024 {
        return None;
    }
    if text.starts_with(START) {
        return parse_tagged(text);
    }
    let (body, suffix) = match text.strip_suffix(STRAY_END) {
        Some(json) => (json.trim_end(), true),
        None => (text, false),
    };
    let ticks = "\x60\x60\x60";
    let body = if let Some(fenced) = body.strip_prefix(ticks) {
        let (lang, content) = fenced.split_once('\n')?;
        if !matches!(lang.trim(), "" | "json" | "JSON") {
            return None;
        }
        content.strip_suffix(ticks)?.trim()
    } else {
        body
    };
    let obj = single_object(body)?;
    if obj["action"] == "tool" {
        let Value::Object(mut fields) = obj else {
            return None;
        };
        // Accept a single explicit argument bag in place of flattened fields.
        // An inner action/tool must never override the selected function.
        if let Some(args) = fields
            .remove("params")
            .or_else(|| fields.remove("arguments"))
        {
            if fields.len() != 2 || !fields.contains_key("tool") {
                return None;
            }
            let Value::Object(args) = args else {
                return None;
            };
            if args.contains_key("action") || args.contains_key("tool") {
                return None;
            }
            fields.extend(args);
        }
        return normalize("tool", fields);
    }
    if suffix
        || ["tool", "command", "params", "arguments"]
            .iter()
            .any(|key| obj.get(key).is_some())
    {
        return None;
    }
    Some(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn envelope(name: &str, fields: &[(&str, &str)]) -> String {
        let body: String = fields
            .iter()
            .map(|(k, v)| format!("{ARG}{k}\" string=\"true\">{v}{ENDARG}\n"))
            .collect();
        format!("{START}\n{INVOKE}{name}\">\n{body}{ENDCALL}\n{END}")
    }
    #[test]
    fn one_isolated_tool_request_with_explicit_name_or_action() {
        let obj = json!({"action":"tool","tool":"shell","command":"pwd"});
        for input in [
            envelope("tool", &[("action", "shell"), ("command", "pwd")]),
            envelope(
                "tool",
                &[("action", "tool"), ("tool", "shell"), ("command", "pwd")],
            ),
            envelope("shell", &[("command", "pwd")]),
            obj.to_string(),
            format!("{obj}\n{STRAY_END}"),
        ] {
            assert_eq!(decode(&input), Some(obj.clone()));
        }
    }
    #[test]
    fn arguments_can_have_one_unambiguous_location() {
        let flat = json!({"action":"tool","tool":"write","path":"file","content":"正文"});
        for key in ["params", "arguments"] {
            let wrapped =
                json!({"action":"tool","tool":"write",(key):{"path":"file","content":"正文"}});
            assert_eq!(decode(&wrapped.to_string()), Some(flat.clone()));
        }
        for invalid in [
            r#"{"action":"tool","tool":"shell","params":{"command":"a","command":"b"}}"#,
            r#"{"action":"tool","tool":"shell","params":{"command":"a"},"command":"b"}"#,
            r#"{"action":"tool","tool":"read","arguments":{"tool":"write","path":"a"}}"#,
            r#"{"action":"tool","tool":"shell","params":{"command":"a"},"arguments":{}}"#,
            r#"{"action":"tool","tool":"list","params":[]}"#,
        ] {
            assert!(decode(invalid).is_none());
        }
    }

    #[test]
    fn parameter_types_and_unicode_are_preserved() {
        let msg=format!("{START}{INVOKE}action\" string=\"true\">tool{ENDARG}\n{ARG}tool\" string=\"true\">read{ENDARG}\n{ARG}path\" string=\"true\">目录/文本.txt{ENDARG}\n{ARG}offset\" string=\"false\">7{ENDARG}{ENDCALL}{END}");
        assert_eq!(
            decode(&msg),
            Some(json!({"action":"tool","tool":"read","path":"目录/文本.txt","offset":7}))
        );
    }
    #[test]
    fn non_tool_decisions_are_separate() {
        let done = json!({"action":"done","progress":"报告","outputs":{"text":"data"}});
        assert_eq!(decode(&done.to_string()), Some(done.clone()));
        assert!(decode(&format!("{done}{STRAY_END}")).is_none());
        assert!(decode(&envelope("done", &[("progress", "不要执行")])).is_none());
    }

    #[test]
    fn study_practice_remains_an_employee_decision() {
        let request = json!({"op":"practice","tool":"list_files","purpose":"查看练习"});
        let raw = envelope(
            "tool",
            &[("action", "study"), ("request", &request.to_string())],
        )
        .replace("request\" string=\"true", "request\" string=\"false");
        assert_eq!(
            decode(&raw),
            Some(json!({"action":"study","request":request}))
        );
        assert!(decode(&raw.replace("name=\"request\"", "name=\"command\"")).is_none());
    }

    #[test]
    fn explicit_support_envelope_is_never_an_executable_tool() {
        let raw = envelope(
            "tool",
            &[
                ("action", "request_support"),
                ("recipients", r#"["a","b"]"#),
                ("minutes", "10"),
                ("topic", "请核实版本"),
                ("progress", "私有进度"),
            ],
        )
        .replace("recipients\" string=\"true", "recipients\" string=\"false")
        .replace("minutes\" string=\"true", "minutes\" string=\"false");
        let expected = json!({"action":"request_support","recipients":["a","b"],
            "minutes":10,"topic":"请核实版本","progress":"私有进度"});
        assert_eq!(decode(&raw), Some(expected.clone()));
        assert_eq!(decode(&expected.to_string()), Some(expected));
        for bad in [
            raw.replace(ENDCALL, ""),
            raw.replace("name=\"topic\"", "name=\"tool\""),
            raw.replace("name=\"topic\"", "name=\"outputs\""),
            raw.replace("name=\"topic\"", "name=\"command\""),
            raw.replace("name=\"topic\"", "name=\"action\""),
            raw.replace("request_support", "approve"),
            format!("{raw}{raw}"),
            format!("说明 {raw}"),
            envelope("shell", &[("command", "pwd"), ("recipients", "[]")]),
        ] {
            assert!(decode(&bad).is_none());
        }
    }
    #[test]
    fn input_review_preserves_the_submission_and_cannot_choose_a_recipient() {
        let raw = envelope(
            "tool",
            &[
                ("action", "request_input_review"),
                ("source", "task-id"),
                ("submission", "3"),
                ("output", "answer"),
                ("question", "请核对前提"),
                ("progress", "等待复核"),
            ],
        )
        .replace("submission\" string=\"true", "submission\" string=\"false");
        assert_eq!(decode(&raw).unwrap()["submission"], 3);
        assert!(decode(&raw.replace("name=\"source\"", "name=\"recipient\"")).is_none());
    }
    #[test]
    fn reject_mixed_or_ambiguous_envelopes() {
        let a = envelope("tool", &[("tool", "list"), ("path", ".")]);
        for msg in [
            r#"{"action":"tool","tool":"shell","command":"pwd","command":"ls"}"#.to_owned(),
            r#"{"action":"tool","tool":"read","tool":"list","path":"."}"#.to_owned(),
            format!("{a}{a}"),
            format!("example {a}"),
            format!("{a} extra"),
            a.replace(ENDCALL, ""),
            envelope("tool", &[("tool", "list"), ("tool", "write")]),
            envelope("pwsh", &[("command", "pwd")]),
            envelope("tool", &[("tool", "read"), ("action", "write")]),
            envelope("tool", &[("action", "shell"), ("command", "  ")]),
            envelope("shell", &[("command", "pwd"), ("progress", "done")]),
            r#"{"action":"tool","tool":"shell","command":"pwd"} {"action":"done"}"#.to_owned(),
        ] {
            assert!(decode(&msg).is_none());
        }
    }
}
