//! Dynamic tool RPCs. A turn has exactly one authority; the model never
//! supplies a host path, a container identity, or its own permission tier.
use super::*;

pub(super) enum Access<'a> {
    None,
    Native,
    Evidence(Option<&'a Path>),
    Container(&'a isolated::Tools),
}

fn function(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"type":"function","name":name,"description":description,
        "inputSchema":{"type":"object","properties":properties,"required":required,
        "additionalProperties":false}})
}

pub(super) fn container_specs(write: bool) -> Vec<Value> {
    let path = json!({"type":"string","description":"相对 /work 的路径"});
    let offset = json!({"type":"integer","minimum":0});
    let mut tools = vec![
        function(
            "list",
            "列出授权目录，按 next_offset 继续翻页。",
            json!({"path":path,"offset":offset,"limit":{"type":"integer","minimum":1,"maximum":160}}),
            &[],
        ),
        function(
            "read",
            "读取 UTF-8 文本，按 next_offset 继续翻页。",
            json!({"path":path,"offset":offset,"limit":{"type":"integer","minimum":1,"maximum":48000}}),
            &["path"],
        ),
        function(
            "read_image",
            "查看授权目录内的 PNG 或 JPEG 图片。",
            json!({"path":path}),
            &["path"],
        ),
    ];
    if write {
        tools.extend([
            function("write","在任务目录中写入 UTF-8 文件。默认覆盖，append 为 true 时追加。",
                json!({"path":path,"content":{"type":"string"},"append":{"type":"boolean"}}), &["path","content"]),
            function("edit","将文件中唯一匹配的 old 文本替换为 new。",
                json!({"path":path,"old":{"type":"string"},"new":{"type":"string"}}), &["path","old","new"]),
            function("shell","在本任务的独立断网 Linux 容器中运行 Bash。工作目录 /work 持久化，/tmp 仅本次调用可见。timeout 单位为秒。",
                json!({"command":{"type":"string"},"timeout":{"type":"integer","minimum":1,"maximum":600}}), &["command"]),
        ]);
    }
    tools
}

impl Access<'_> {
    pub(super) fn specs(&self) -> Vec<Value> {
        match self {
            Self::None | Self::Native => Vec::new(),
            Self::Evidence(_) => vec![function("read_evidence",
                "读取验收快照内的 UTF-8 文件或图片。path 使用快照提供的相对路径，文本支持按字符 offset 分页。",
                json!({"path":{"type":"string"},"offset":{"type":"integer","minimum":0}}), &["path"])],
            Self::Container(tools) => container_specs(tools.permitted("write")),
        }
    }

    pub(super) async fn call(&self, params: &Value, emit: EventCallback<'_>) -> Result<Value> {
        let name = params["tool"].as_str().context("missing tool name")?;
        let args = &params["arguments"];
        let event = || {
            emit(RuntimeEvent::ToolCall {
                step: 1,
                tool: name.to_owned(),
            })
        };
        match self {
            Self::Container(tools) if tools.permitted(name) => {
                event();
                let result = tools.call(name, args).await?;
                let content = match (result["image"].as_str(), result["mime"].as_str()) {
                    (Some(bytes), Some(mime)) => {
                        json!({"type":"inputImage","imageUrl":format!("data:{mime};base64,{bytes}")})
                    }
                    _ => json!({"type":"inputText","text":result.to_string()}),
                };
                Ok(json!({"success":result.get("error").is_none(),"contentItems":[content]}))
            }
            Self::Evidence(root) if name == "read_evidence" => {
                event();
                Ok(match evidence(*root, args) {
                    Ok(content) => json!({"success":true,"contentItems":[content]}),
                    Err(_) => {
                        json!({"success":false,"contentItems":[{"type":"inputText","text":"该文件不可读或超出快照限制"}]})
                    }
                })
            }
            _ => anyhow::bail!("Codex 请求了未经授权的工具，已终止本轮"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_sets_are_disjoint_from_host_execution() {
        let names = |write| {
            container_specs(write)
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), ["list", "read", "read_image"]);
        assert_eq!(
            names(true),
            ["list", "read", "read_image", "write", "edit", "shell"]
        );
        assert!(Access::None.specs().is_empty());
        assert_eq!(Access::Evidence(None).specs()[0]["name"], "read_evidence");
    }

    #[tokio::test]
    async fn no_tools_and_evidence_cannot_dispatch_commands() {
        let request = json!({"tool":"shell","arguments":{"command":"true"}});
        for mode in [Access::None, Access::Evidence(None), Access::Native] {
            assert!(mode
                .call(&request, &|_| panic!("unauthorized dispatch"))
                .await
                .is_err());
        }
    }
}
