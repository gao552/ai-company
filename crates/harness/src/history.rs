use super::Session;
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const HISTORY_BYTES: usize = 256 * 1024;

// Keep only a fingerprint once a call leaves the model context.
fn fingerprint(call: &Value) -> String {
    let f = &call["function"];
    let args = serde_json::from_str::<Value>(f["arguments"].as_str().unwrap())
        .unwrap_or_else(|_| f["arguments"].clone());
    format!("{:x}", Sha256::digest(json!([f["name"], args]).to_string()))
}

impl Session {
    pub(super) fn was_processed(&self, id: &str, call: &Value) -> Result<bool> {
        let prior = self.archived.get(id).cloned().or_else(|| {
            self.history
                .iter()
                .filter_map(|m| m["tool_calls"].as_array())
                .flatten()
                .find(|old| old["id"] == id)
                .map(fingerprint)
        });
        let Some(prior) = prior else { return Ok(false) };
        ensure!(
            prior == fingerprint(call),
            "tool call ID reused with different arguments"
        );
        Ok(true)
    }

    pub(super) fn append_batch(&mut self, batch: Vec<Value>) -> Result<()> {
        let size = serde_json::to_vec(&batch)?.len();
        ensure!(size <= 8 * 1024 * 1024, "tool batch size limit");
        // Never split assistant/tool pairs or discard the latest tool results.
        let mut budget = HISTORY_BYTES.saturating_sub(size);
        let mut keep = self.history.len();
        for (start, m) in self.history.iter().enumerate().rev() {
            if m["role"] != "assistant" {
                continue;
            }
            let bytes = serde_json::to_vec(&self.history[start..keep])?.len();
            if bytes > budget {
                break;
            }
            budget -= bytes;
            keep = start;
        }
        let mut start = 0;
        while start < keep {
            let assistant = &self.history[start];
            let calls = assistant["tool_calls"].as_array().unwrap();
            let mut actions = Vec::new();
            for (i, call) in calls.iter().enumerate() {
                self.archived
                    .insert(call["id"].as_str().unwrap().to_owned(), fingerprint(call));
                let f = &call["function"];
                let args = serde_json::from_str::<Value>(f["arguments"].as_str().unwrap())
                    .unwrap_or_default();
                let result = &self.history[start + 1 + i]["content"];
                let result =
                    serde_json::from_str::<Value>(result.as_str().unwrap()).unwrap_or_default();
                actions.push(json!({
                    "tool":f["name"].as_str().unwrap().chars().take(64).collect::<String>(),
                    "path":args["path"].as_str().filter(|s| s.len() <= 240),
                    "error":result["error"],"exit":result["exit"]
                }));
            }
            let progress = assistant["content"].as_str().unwrap_or_default();
            let offset = progress.char_indices().rev().nth(511).map_or(0, |(i, _)| i);
            self.recent
                .push(json!({"progress":&progress[offset..],"actions":actions}));
            if self.recent.len() > 8 {
                self.recent.remove(0);
            }
            start += 1 + calls.len();
        }
        self.history.drain(..keep);
        self.history.extend(batch);
        Ok(())
    }
}
