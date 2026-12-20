//! Keep stable, already-authorized fields ahead of per-step observations.
use serde::Serializer;
use serde_json::Value;

pub(crate) fn prompt_json(value: &Value) -> String {
    let Some(object) = value.as_object() else {
        return value.to_string();
    };
    // Sorting the outer envelope only keeps source order, tool arguments and
    // the exact assignment string intact. Never introduce a shared history.
    let mut entries: Vec<_> = object.iter().collect();
    entries.sort_by_key(|(key, _)| match key.as_str() {
        "role" | "employee" | "position" | "purpose" => 0,
        "tools" | "my_profile" | "library" => 1,
        "assignment" | "goals" | "edges" => 2,
        "sources" | "practices" => 3,
        "coordination" | "counts" => 4,
        // The same source page can be deliberately opened again. Keep its
        // bytes before counters and history that change even on a reread.
        "last" => 5,
        "checkpoint" | "progress" | "remaining" | "recent" => 6,
        _ => 4,
    });
    let mut output = Vec::new();
    serde_json::Serializer::new(&mut output)
        .collect_map(entries)
        .expect("JSON object with string keys");
    String::from_utf8(output).expect("JSON is UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn volatile_training_fields_no_longer_split_the_role_and_tools() {
        let a = json!({"counts":{"goals":1},"last":{"text":"a"},"remaining":3,
            "tools":{"read":["path","offset?"]},"role":{"title":"美术负责人"},
            "goals":[{"id":1}],"unknown":["b","a"]});
        let mut b = a.clone();
        b["counts"]["goals"] = json!(2);
        b["remaining"] = json!(2);
        b["last"]["text"] = json!("b");
        let common = r#"{"role":{"title":"美术负责人"},"tools":{"read":["path","offset?"]},"goals":[{"id":1}],"#;
        for data in [a, b] {
            let text = prompt_json(&data);
            assert!(text.starts_with(common));
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), data);
        }
    }

    #[test]
    fn changing_research_notes_preserves_profile_prefix_and_assignment_bytes() {
        let a = json!({"employee":"甲","position":"设计","purpose":"agenda",
            "my_profile":{"skills":["B","A"]},"library":[],"assignment":"{ \"note\" : \"旧\" }"});
        let mut b = a.clone();
        b["assignment"] = json!("{ \"note\" : \"新\" }");
        let start = prompt_json(&a);
        let next = prompt_json(&b);
        let prefix = start.split_once("\"assignment\":").unwrap().0;
        assert!(prefix.contains("my_profile") && next.starts_with(prefix));
        assert_eq!(serde_json::from_str::<Value>(&next).unwrap(), b);
        assert_eq!(prompt_json(&json!(["z", "a"])), r#"["z","a"]"#);
    }
}
