//! Translate a finished learning graph once. No generated summaries or model calls.
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

#[derive(Deserialize)]
struct Graph {
    schema: u32,
    request: Uuid,
    finished: bool,
    goals: Vec<Value>,
    edges: Vec<Edge>,
    sources: Vec<Value>,
    practices: Vec<Value>,
    #[serde(default)]
    revisions: Vec<Value>,
}

#[derive(Deserialize)]
struct Edge {
    goal: u32,
    target: u32,
    relation: String,
}

fn record(kind: &str, ordinal: usize, title: &str, metadata: &Value) -> Value {
    json!({"id":Uuid::new_v4(),"kind":kind,"ordinal":ordinal,"title":title,"metadata":metadata})
}

fn node(kind: &str, title: &str, content: &str) -> Value {
    json!({"id":Uuid::new_v4(),"kind":kind,"title":title,"content":content})
}

pub struct Archive {
    pub records: Vec<Value>,
    pub nodes: Vec<Value>,
    pub links: Vec<Value>,
    pub evidence: Vec<Value>,
}

pub fn prepare(request: Uuid, bytes: &[u8], handbook: &Value) -> Option<Archive> {
    let graph: Graph = serde_json::from_slice(bytes).ok()?;
    if graph.request != request || graph.schema != 1 || !graph.finished || graph.goals.is_empty() {
        return None;
    }
    let mut records = Vec::new();
    let mut nodes = Vec::new();
    let mut links = Vec::new();
    let mut evidence = Vec::new();
    let mut index = HashMap::new();
    for (kind, items, field) in [
        ("material", &graph.sources, "title"),
        ("practice", &graph.practices, "purpose"),
    ] {
        for (i, item) in items.iter().enumerate() {
            if item["id"] != i + 1 {
                return None;
            }
            let source = record(kind, i + 1, item[field].as_str()?, item);
            index.insert((kind, (i + 1) as u64), source["id"].clone());
            records.push(source);
        }
    }
    let book = record("handbook", 1, "岗位手册", handbook);
    let mut topics = HashMap::new();
    for (i, goal) in graph.goals.iter().enumerate() {
        if goal["id"] != i + 1 {
            return None;
        }
        let title = goal["title"].as_str()?;
        let complete = goal["complete"].as_bool()?;
        let topic = node(
            "topic",
            title,
            if complete {
                "培训时已完成"
            } else {
                "培训时尚未解决"
            },
        );
        let id = &topic["id"];
        topics.insert((i + 1) as u32, id.clone());
        let mut origin = record("goal", i + 1, title, goal);
        origin["metadata"]["topic"] = id.clone();
        evidence.push(json!({"revision":id,"record":origin["id"]}));
        if i == 0 {
            evidence.push(json!({"revision":id,"record":book["id"]}));
        }
        let conclusion = goal["conclusion"].as_str()?;
        let mut citations = vec![origin["id"].clone()];
        for (field, kind) in [("sources", "material"), ("practices", "practice")] {
            for n in goal[field].as_array()? {
                citations.push(index.get(&(kind, n.as_u64()?))?.clone());
            }
        }
        for (n, prior) in graph
            .revisions
            .iter()
            .enumerate()
            .filter(|(_, r)| r["id"] == i + 1)
        {
            let revision = record("revision", n + 1, title, prior);
            evidence.push(json!({"revision":id,"record":revision["id"]}));
            records.push(revision);
        }
        if !conclusion.trim().is_empty() {
            let knowledge = node("knowledge", title, conclusion);
            origin["metadata"]["knowledge"] = knowledge["id"].clone();
            links.push(json!({"source":id,"target":knowledge["id"],"description":""}));
            for citation in citations {
                evidence.push(json!({"revision":knowledge["id"],"record":citation}));
            }
            nodes.push(knowledge);
        } else {
            for citation in citations.into_iter().skip(1) {
                evidence.push(json!({"revision":id,"record":citation}));
            }
        }
        records.push(origin);
        nodes.push(topic);
    }
    records.push(book);
    // Learning can record several explanations for the same pair of goals.
    let mut relations = BTreeMap::new();
    for edge in graph.edges {
        relations
            .entry((edge.goal, edge.target))
            .or_insert_with(Vec::new)
            .push(edge.relation);
    }
    for ((from, to), notes) in relations {
        links.push(json!({"source":topics.get(&from)?,"target":topics.get(&to)?,"description":notes.join("\n")}));
    }
    Some(Archive {
        records,
        nodes,
        links,
        evidence,
    })
}
