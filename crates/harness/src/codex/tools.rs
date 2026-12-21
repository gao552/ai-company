//! Dynamic tool RPCs. A turn has exactly one authority; the model never
//! supplies a host path, a container identity, or its own permission tier.
use super::*;
use crate::dsh::isolated::{Outputs, Viewer};

#[derive(Default)]
pub(super) struct TurnCache {
    outputs: Outputs,
    pub(super) viewer: Viewer,
}

pub(super) enum Access<'a> {
    None,
    Native,
    Evidence(Option<&'a Path>),
    Container {
        tools: &'a isolated::Tools,
        runtime: &'a CodexRuntime,
        req: &'a RuntimeRequest<'a>,
        cache: &'a mut TurnCache,
    },
}

fn function(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"type":"function","name":name,"description":description,
        "inputSchema":{"type":"object","properties":properties,"required":required,
        "additionalProperties":false}})
}

pub(super) fn container_specs(write: bool, coordination: bool) -> Vec<Value> {
    let path = json!({"type":"string","description":"相对 /work 的路径"});
    let offset = json!({"type":"integer","minimum":0});
    let limit = json!({"type":"integer","minimum":1,"maximum":48000});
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
            json!({"path":path,"offset":offset,"limit":limit}),
            &["path"],
        ),
        function(
            "read_image",
            "查看 PNG 或 JPEG 原图，path 和 paths 二选一。若只需核实细节，可附 question 让同模型独立观察，仅返回文字。相同图片和问题本轮可复用，refresh 可重新观察。随时可直接看原图。",
            json!({"path":path,"paths":{"type":"array","items":path,"minItems":1,"maxItems":6},
                "question":{"type":"string","minLength":1,"maxLength":4000},"refresh":{"type":"boolean"}}),
            &[],
        ),
        function(
            "read_context",
            "按需回读当前授权的任务原文 task、已保存进度 progress 或本轮长输出编号 results，文本按字符分页。",
            json!({"section":{"type":"string","enum":["task","progress","results"]},"offset":offset,"limit":limit}),
            &[],
        ),
    ];
    if write {
        tools.extend([
            function("write","在任务目录中写入 UTF-8 文件。默认覆盖，append 为 true 时追加。",
                json!({"path":path,"content":{"type":"string"},"append":{"type":"boolean"}}), &["path","content"]),
            function("edit","将文件中唯一匹配的 old 文本替换为 new。",
                json!({"path":path,"old":{"type":"string"},"new":{"type":"string"}}), &["path","old","new"]),
            function("shell","在本任务的独立断网 Linux 容器中运行 Bash。/work 持久化，/tmp 仅本次调用可见。timeout 单位为秒。捕获前 48000 字节，默认预览首尾共 6000 字符。可调 limit 或用 result 分页回读。",
                json!({"command":{"type":"string"},"timeout":{"type":"integer","minimum":1,"maximum":600},"limit":limit}), &["command"]),
            function("result","按 preview.result_id 分页回读本轮命令输出，无需重跑。offset 和 limit 以字符为单位。",
                json!({"result_id":{"type":"string"},"offset":offset,"limit":limit}), &["result_id"]),
        ]);
    }
    if coordination {
        tools.push(function(
            "coordination",
            "回查本次工作获授权的协作信息。",
            json!({}),
            &[],
        ));
    }
    tools
}

fn feedback(data: Value, images: Vec<RuntimeImage>) -> Value {
    let mut items = vec![json!({"type":"inputText","text":data.to_string()})];
    for image in images {
        let url = format!("data:{};base64,{}", image.mime_type, image.base64_data);
        items.push(json!({"type":"inputImage","imageUrl":url}));
    }
    json!({"success":data.get("error").is_none(),"contentItems":items})
}

impl Access<'_> {
    pub(super) fn specs(&self) -> Vec<Value> {
        match self {
            Self::None | Self::Native => Vec::new(),
            Self::Evidence(_) => vec![function("read_evidence",
                "读取验收快照内的 UTF-8 文件或图片。path 使用快照提供的相对路径，文本支持按字符 offset 分页。",
                json!({"path":{"type":"string"},"offset":{"type":"integer","minimum":0}}), &["path"])],
            Self::Container { tools, req, .. } =>
                container_specs(tools.permitted("write"), req.coordination.is_some()),
        }
    }

    pub(super) async fn call(&mut self, params: &Value, emit: EventCallback<'_>) -> Result<Value> {
        let name = params["tool"].as_str().context("missing tool name")?;
        let args = &params["arguments"];
        let event = || {
            RuntimeEvent::start_tool(
                emit,
                1,
                if name == "read_image" && args.get("question").is_some() {
                    "inspect_images"
                } else {
                    name
                },
            )
        };
        match self {
            Self::Container {
                tools,
                runtime,
                req,
                cache,
            } if tools.permitted(name)
                || name == "read_context"
                || (name == "result" && tools.permitted("shell"))
                || (name == "coordination" && req.coordination.is_some()) =>
            {
                let id = event();
                let result = match name {
                    "read_image" => {
                        let (data, images) = cache
                            .viewer
                            .read_images(tools, args, |question, images| {
                                runtime.observe(question, images, emit)
                            })
                            .await?;
                        RuntimeEvent::finish_tool(emit, id, &data);
                        return Ok(feedback(data, images));
                    }
                    "read_context" => {
                        cache
                            .outputs
                            .recall(args, req.user_prompt, req.saved_progress)
                    }
                    "result" => cache.outputs.page(args),
                    "coordination" => json!({"coordination":req.coordination}),
                    "shell" => cache.outputs.preview(tools.call(name, args).await?, args),
                    _ => tools.call(name, args).await?,
                };
                RuntimeEvent::finish_tool(emit, id, &result);
                Ok(feedback(result, Vec::new()))
            }
            Self::Evidence(root) if name == "read_evidence" => {
                let id = event();
                let result = match evidence(*root, args) {
                    Ok(content) => json!({"success":true,"contentItems":[content]}),
                    Err(_) => {
                        json!({"success":false,"contentItems":[{"type":"inputText","text":"该文件不可读或超出快照限制"}]})
                    }
                };
                RuntimeEvent::finish_tool(emit, id, &result);
                Ok(result)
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
        let names = |write, coordination| {
            container_specs(write, coordination)
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(false, false),
            ["list", "read", "read_image", "read_context"]
        );
        assert_eq!(
            names(true, true),
            [
                "list",
                "read",
                "read_image",
                "read_context",
                "write",
                "edit",
                "shell",
                "result",
                "coordination"
            ]
        );
        assert!(Access::None.specs().is_empty());
        assert_eq!(Access::Evidence(None).specs()[0]["name"], "read_evidence");
    }

    #[tokio::test]
    async fn container_tools_cannot_cross_into_other_access_modes() {
        for spec in container_specs(true, true) {
            let request = json!({"tool":spec["name"],"arguments":{}});
            for mut mode in [Access::None, Access::Evidence(None), Access::Native] {
                assert!(mode
                    .call(&request, &|_| panic!("unauthorized dispatch"))
                    .await
                    .is_err());
            }
        }
    }

    #[test]
    fn direct_images_preserve_bytes_separately_from_the_text_and_aliases() {
        let image = RuntimeImage {
            mime_type: "image/jpeg".into(),
            base64_data: "aW1hZ2U=".into(),
        };
        let data = json!({"各请求项对应附图编号":[1,1]});
        let result = feedback(data.clone(), vec![image]);
        let items = result["contentItems"].as_array().unwrap();
        assert_eq!(result["success"], true);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            json!({"type":"inputText","text":data.to_string()})
        );
        assert_eq!(
            items[1],
            json!({"type":"inputImage","imageUrl":"data:image/jpeg;base64,aW1hZ2U="})
        );
        assert_eq!(
            feedback(json!({"error":"unavailable"}), vec![])["success"],
            false
        );
    }
}
