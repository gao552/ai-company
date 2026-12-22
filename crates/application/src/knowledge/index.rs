//! Employee-only navigation hints. Only the store can supply source identifiers.
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_BRIEF_BYTES: usize = 2_500;

#[derive(Deserialize)]
struct Answer {
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    summary: String,
    sources: Vec<usize>,
}

/// Bind each model-selected number to an exact revision or work record.
/// An explicit empty list is valid. A broken answer must not replace the index.
pub fn consolidate(candidates: &[Value], answer: &str) -> Option<Vec<Value>> {
    let answer: Answer = serde_json::from_str(answer).ok()?;
    if answer.entries.len() > 10 {
        return None;
    }
    let mut entries = Vec::new();
    for entry in answer.entries {
        let summary = entry.summary.trim();
        if summary.is_empty()
            || summary.contains('\0')
            || summary.chars().count() > 120
            || !(1..=3).contains(&entry.sources.len())
        {
            return None;
        }
        let mut sources = Vec::new();
        for number in entry.sources {
            let key = candidates.get(number.checked_sub(1)?)?["key"].as_str()?;
            if sources.contains(&key) {
                return None;
            }
            sources.push(key);
        }
        entries.push(json!({"summary":summary,"sources":sources}));
    }
    Some(entries)
}

fn reference(candidate: &Value) -> Value {
    if let Some(record) = candidate.get("record") {
        json!({"record":record})
    } else {
        json!({"id":candidate["id"],"version":candidate["version"]})
    }
}

/// Drop the whole hint if any source has expired or changed. Before the first
/// successful consolidation, expose only knowledge titles and their references.
pub fn brief(candidates: &[Value], entries: Option<&[Value]>) -> Vec<Value> {
    let mut result = Vec::new();
    let mut bytes = 2; // Array brackets. Count commas and JSON escaping as well.
    let mut append = |summary: &str, sources: Vec<Value>| {
        let item = json!({"summary":summary,"sources":sources});
        let size = item.to_string().len() + usize::from(!result.is_empty());
        if bytes + size <= MAX_BRIEF_BYTES {
            bytes += size;
            result.push(item);
        }
    };
    if let Some(entries) = entries {
        for entry in entries {
            let keys = entry["sources"].as_array().unwrap();
            let sources: Option<Vec<_>> = keys
                .iter()
                .map(|key| candidates.iter().find(|c| c["key"] == *key).map(reference))
                .collect();
            if let Some(sources) = sources {
                append(entry["summary"].as_str().unwrap(), sources);
            }
        }
    } else {
        for candidate in candidates.iter().filter(|c| c["id"].is_string()).take(6) {
            let title: String = candidate["title"]
                .as_str()
                .unwrap()
                .chars()
                .take(60)
                .collect();
            append(&title, vec![reference(candidate)]);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidates() -> [Value; 2] {
        [
            json!({"key":"r2","id":"node","version":2,"title":"检查","excerpt":"正文"}),
            json!({"key":"event","record":"event","title":"退回","excerpt":"意见"}),
        ]
    }

    #[test]
    fn combined_hint_requires_every_exact_source() {
        let mut items = candidates();
        let raw = json!({"entries":[{"summary":" 核实反馈 ","sources":[2,1],"id":"forged"}]});
        let entries = consolidate(&items, &raw.to_string()).unwrap();
        assert_eq!(
            entries,
            [json!({"summary":"核实反馈","sources":["event","r2"]})]
        );
        assert_eq!(
            brief(&items, Some(&entries)),
            [json!({
                "summary":"核实反馈","sources":[{"record":"event"},{"id":"node","version":2}]
            })]
        );
        items[0]["key"] = json!("r3");
        assert!(brief(&items, Some(&entries)).is_empty());
        assert_eq!(
            brief(&items, None),
            [json!({
                "summary":"检查","sources":[{"id":"node","version":2}]
            })]
        );
        assert!(brief(&items, Some(&[])).is_empty());
    }

    #[test]
    fn reject_invalid_batches_but_allow_explicit_empty_index() {
        let items = candidates();
        assert_eq!(consolidate(&items, r#"{"entries":[]}"#), Some(vec![]));
        let first = json!({"summary":"有效","sources":[1]});
        for bad in [
            json!({"summary":"有效","sources":[]}),
            json!({"summary":"越界","sources":[0]}),
            json!({"summary":"越界","sources":[3]}),
            json!({"summary":"重复","sources":[2,2]}),
            json!({"summary":"  ","sources":[1]}),
            json!({"summary":"甲\0乙","sources":[1]}),
            json!({"summary":"字".repeat(121),"sources":[1]}),
        ] {
            let raw = json!({"entries":[first,bad]});
            assert!(consolidate(&items, &raw.to_string()).is_none());
        }
        let raw = json!({"entries":vec![first;11]});
        assert!(consolidate(&items, &raw.to_string()).is_none());
    }

    #[test]
    fn budget_counts_escaped_json_bytes_and_never_splits_an_entry() {
        let items = candidates();
        let long = "灯\"".repeat(60);
        let raw = json!({"entries":vec![json!({"summary":long,"sources":[1,2]});10]});
        let entries = consolidate(&items, &raw.to_string()).unwrap();
        let mut output = brief(&items, Some(&entries));
        assert!(output.len() < entries.len());
        assert_eq!(output[0]["summary"], long);
        assert!(serde_json::to_vec(&output).unwrap().len() <= MAX_BRIEF_BYTES);
        output.push(output[0].clone());
        assert!(serde_json::to_vec(&output).unwrap().len() > MAX_BRIEF_BYTES);
    }
}
