use crate::{sandbox, Files};
use serde_json::{json, Value};

pub fn schema(commands: bool) -> Value {
    let mut tools = vec![];
    let mut add = |name: &str, description: &str, fields: &[&str]| {
        let properties: serde_json::Map<String, Value> = fields
            .iter()
            .map(|k| (k.to_string(), json!({"type":"string"})))
            .collect();
        tools.push(json!({"type":"function","function":{"name":name,"description":description,
            "parameters":{"type":"object","properties":properties,"required":fields,"additionalProperties":false}}}));
    };
    add(
        "list_files",
        "列出当前任务工作区的 UTF-8 文件，路径相对工作区。",
        &[],
    );
    add(
        "read_file",
        "读取文本文件。长文件可用 start 和 count 指定字符偏移和长度（十进制字符串）。",
        &["path"],
    );
    add(
        "write_file",
        "创建或替换整个文本文件，自动创建目录。",
        &["path", "content"],
    );
    add(
        "edit_file",
        "精确替换一处唯一匹配的文本。",
        &["path", "old", "new"],
    );
    add(
        "search_files",
        "按字面文本查找，返回文件、行号和片段。",
        &["query"],
    );
    add(
        "read_shared_file",
        "按任务中 company-file:UUID 引用读取共享文本，只传 UUID。",
        &["id"],
    );
    add("view_image", "查看工作区 SVG 或 PNG/JPEG data URL 文本文件，每批限一张。crop 为原图像素 x,y,width,height，max_side 为输出最长边 1..1536，默认不超过 1024。SVG 不显示嵌入图片。", &["path"]);
    if commands {
        add(
            "run_python",
            "在独立无网络沙箱中运行 Python 代码，保留工作区文本文件。",
            &["code"],
        );
        add(
            "shell",
            "在独立无网络沙箱中用 /bin/sh 执行命令，保留工作区文本文件。",
            &["command"],
        );
    }
    for key in ["start", "count"] {
        tools[1]["function"]["parameters"]["properties"][key] = json!({"type":"string"});
    }
    for key in ["crop", "max_side"] {
        tools[6]["function"]["parameters"]["properties"][key] = json!({"type":"string"});
    }
    Value::Array(tools)
}

fn valid_path(path: &str) -> bool {
    path.len() <= 240
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

pub(super) fn valid_files(files: &Files) -> bool {
    files.len() <= 128
        && files.values().map(String::len).sum::<usize>() <= 2 * 1024 * 1024
        && files.keys().all(|p| {
            valid_path(p)
                && p.match_indices('/')
                    .all(|(i, _)| !files.contains_key(&p[..i]))
        })
}

pub async fn execute(
    files: &mut Files,
    image: Option<&str>,
    name: &str,
    raw: &str,
) -> Result<Value, &'static str> {
    let args: Value = serde_json::from_str(raw).map_err(|_| "invalid arguments JSON")?;
    let obj = args.as_object().ok_or("arguments must be an object")?;
    let schemas = schema(image.is_some());
    let def = schemas
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["function"]["name"] == name)
        .ok_or("tool unavailable")?;
    let props = &def["function"]["parameters"]["properties"];
    if obj
        .iter()
        .any(|(k, v)| !v.is_string() || props.get(k).is_none())
    {
        return Err("unexpected argument or type");
    }
    let arg = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .ok_or("missing string argument")
    };
    if obj.contains_key("path") && !valid_path(arg("path")?) {
        return Err("invalid relative path");
    }
    match name {
        "read_shared_file" => {
            let id = arg("id")?
                .parse::<uuid::Uuid>()
                .map_err(|_| "invalid file id")?;
            // Save only a reference. The host hydrates this private tool result
            // against current permissions on every model request.
            Ok(json!({"read_shared_file":id.to_string()}))
        }
        "view_image" => {
            let source = files.get(arg("path")?).ok_or("file not found")?.clone();
            tokio::task::spawn_blocking(move || crate::vision::preview(&source, &args))
                .await
                .map_err(|_| "preview failed")?
        }
        "list_files" => Ok(json!(files.keys().collect::<Vec<_>>())),
        "read_file" => {
            let text = files.get(arg("path")?).ok_or("file not found")?;
            let number = |k: &str, default| {
                if obj.contains_key(k) {
                    arg(k)?.parse::<usize>().map_err(|_| "invalid offset")
                } else {
                    Ok(default)
                }
            };
            let start = number("start", 0)?;
            let count = number("count", 32768)?.clamp(1, 32768);
            let mut chars = text.chars().skip(start);
            let content: String = chars.by_ref().take(count).collect();
            Ok(json!({"content":content,"more":chars.next().is_some()}))
        }
        "write_file" | "edit_file" => {
            let path = arg("path")?;
            let data = if name == "write_file" {
                arg("content")?.to_owned()
            } else {
                let text = files.get(path).ok_or("file not found")?;
                let old = arg("old")?;
                if old.is_empty() || text.find(old).is_none() || text.find(old) != text.rfind(old) {
                    return Err("expected one exact match");
                }
                text.replacen(old, arg("new")?, 1)
            };
            let size = data.len();
            let mut next = files.clone();
            next.insert(path.into(), data);
            if !valid_files(&next) {
                return Err("workspace size or path conflict");
            }
            *files = next;
            Ok(json!({"bytes":size}))
        }
        "search_files" => {
            let q = arg("query")?;
            if q.is_empty() {
                return Err("empty query");
            }
            let mut hits = vec![];
            for (path, text) in files.iter() {
                for (i, line) in text.lines().enumerate() {
                    if line.contains(q) {
                        hits.push(json!({"path":path,"line":i+1,"text":line.chars().take(240).collect::<String>()}));
                    }
                    if hits.len() == 50 {
                        return Ok(json!(hits));
                    }
                }
            }
            Ok(json!(hits))
        }
        "run_python" | "shell" => {
            sandbox::run(
                files,
                image.ok_or("sandbox disabled")?,
                name,
                arg(if name == "shell" { "command" } else { "code" })?,
            )
            .await
        }
        _ => Err("tool unavailable"),
    }
}
