//! Read token counters from a server-owned DSH home. Offsets are on-disk
//! bytes, at a complete JSONL line or a complete, checksummed Zstd frame.
use serde_json::Value;
use std::{
    env,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const MAX_FILE: u64 = 512 * 1024 * 1024;
const MAX_BATCH: u64 = 64 * 1024 * 1024;
const MAX_LINE: u64 = 8 * 1024 * 1024;
const MAX_ROWS: usize = 4096;
const MAX_RESPONSE: u64 = 1024 * 1024;

fn valid_sid(sid: &str) -> bool {
    let raw = sid.strip_prefix("session-").unwrap_or(sid);
    raw.len() == 36 && uuid::Uuid::parse_str(raw).is_ok_and(|id| id.to_string() == raw)
}

fn regular(path: &Path, directory: bool) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false; // includes junctions
        }
    }
    if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    }
}

fn generation(name: &str) -> Option<(u32, bool)> {
    let plain = name.strip_suffix(".zstd").unwrap_or(name);
    let stem = plain.strip_suffix(".jsonl")?;
    let version = if stem == "session" {
        0
    } else {
        let digits = stem.strip_prefix("session.v")?;
        let version = digits.parse::<u32>().ok()?;
        if version == 0 || digits != version.to_string() {
            return None;
        }
        version
    };
    Some((version, name != plain))
}

fn locate(home: &Path, sid: &str) -> Option<PathBuf> {
    if !valid_sid(sid) || !home.is_absolute() || !regular(home, true) {
        return None;
    }
    let root = home.canonicalize().ok()?.join("sessions");
    if !regular(&root, true) {
        return None;
    }
    let mut projects = vec![root.clone()];
    for (i, entry) in fs::read_dir(&root).ok()?.enumerate() {
        if i >= 8192 {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if (name == "_no-cwd" || (name.starts_with("--") && name.ends_with("--")))
            && regular(&entry.path(), true)
        {
            projects.push(entry.path());
        }
    }
    let mut found = None;
    for project in projects {
        let dir = project.join(sid);
        let flat = project.join(format!("{sid}.jsonl"));
        let selected = if regular(&dir, true) {
            // New generations take precedence over the historical base file.
            let mut best = None;
            for (i, entry) in fs::read_dir(&dir).ok()?.enumerate() {
                if i >= 256 {
                    return None;
                }
                let entry = entry.ok()?;
                if let Some(key) = entry.file_name().to_str().and_then(generation) {
                    best = best.max(Some((key, entry.path())));
                }
            }
            best.map(|(_, p)| p)
        } else {
            regular(&flat, false).then_some(flat)
        };
        if let Some(path) = selected {
            if found.is_some()
                || !regular(&path, false)
                || !path.canonicalize().ok()?.starts_with(&root)
            {
                return None;
            }
            found = Some(path);
        }
    }
    found
}

fn clean(row: &Value, summary: bool) -> Option<Value> {
    let mut counters = serde_json::Map::new();
    for key in [
        "inputTokens",
        "outputTokens",
        "totalTokens",
        "cacheReadTokens",
        "cacheWriteTokens",
        "reasoningTokens",
    ] {
        if let Some(n) = row
            .get(key)
            .and_then(Value::as_u64)
            .filter(|n| *n <= u32::MAX as u64)
        {
            counters.insert(key.to_owned(), n.into());
        }
    }
    if counters.is_empty() {
        return None;
    }
    // The envelope supplies the type. Never trust a marker in the usage payload.
    if summary {
        counters.insert("isSummary".into(), true.into());
    }
    Some(Value::Object(counters))
}

fn plain(file: File, limit: u64, sid: &str) -> Option<(u64, Vec<Value>)> {
    let mut stream = BufReader::new(file.take(limit));
    let mut line = Vec::new();
    let mut rows = Vec::new();
    let mut used = 0;
    while rows.len() < MAX_ROWS {
        line.clear();
        stream
            .by_ref()
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)
            .ok()?;
        if !line.ends_with(b"\n") || line.len() as u64 > MAX_LINE {
            break;
        }
        let event: Value = serde_json::from_slice(&line).ok()?;
        if event["type"] == "session" && event["id"] != sid {
            return None;
        }
        let summary = event["type"] == "compaction/summary";
        if summary || event["type"] == "assistant/message" {
            if let Some(row) = clean(&event["data"]["usage"], summary) {
                rows.push(row);
            }
        }
        used += line.len() as u64;
    }
    Some((used, rows))
}

// DSH appends a series of independent frames, each ending in a newline.
// Give the decoder a read-only descriptor, never a model-provided path.
// A torn tail is replayed on the next call. No transcript crosses stdout.
const ZSTD_READER: &str = r#"
import io, json, os, sys, zstandard
stream = sys.stdin.buffer
if os.fstat(stream.fileno()).st_nlink != 1:
    sys.exit(1)
sid, size, cap, line_limit, row_limit = sys.argv[1:]
size, cap, line_limit, row_limit = map(int, (size, cap, line_limit, row_limit))
keys = ('inputTokens', 'outputTokens', 'totalTokens', 'cacheReadTokens', 'cacheWriteTokens', 'reasoningTokens')
decoder = zstandard.ZstdDecompressor(max_window_size=cap)
read = committed = expanded = 0
pending = b''
rows = []
while read < size or pending:
    frame = decoder.decompressobj()
    body = bytearray()
    while not frame.eof:
        if not pending:
            pending = stream.read(min(512, size - read))
            read += len(pending)
            if not pending:
                break
        piece = frame.decompress(pending)
        expanded += len(piece)
        if expanded > cap:
            sys.exit(1)
        body.extend(piece)
        pending = frame.unused_data
    if not frame.eof or not body.endswith(b'\n'):
        break
    for line in io.BytesIO(body):
        if len(line) > line_limit:
            sys.exit(1)
        event = json.loads(line)
        if event.get('type') == 'session' and event.get('id') != sid:
            sys.exit(1)
        if event.get('type') in ('assistant/message', 'compaction/summary'):
            usage = event.get('data', {}).get('usage')
            if isinstance(usage, dict):
                row = {k:usage[k] for k in keys if type(usage.get(k)) is int and 0 <= usage[k] <= 4294967295}
                if row:
                    rows.append([event['type'] == 'compaction/summary', row])
                    if len(rows) > row_limit:
                        sys.exit(1)
    committed = read - len(pending)
    if len(rows) >= row_limit:
        break
print(json.dumps([committed, rows], separators=(',', ':')))
"#;

fn compressed(
    file: File,
    limit: u64,
    sid: &str,
    home: &Path,
    python: &Path,
) -> Option<(u64, Vec<Value>)> {
    if !python.is_absolute() {
        return None;
    }
    let exe = python.canonicalize().ok()?;
    if !exe.is_file() || exe.starts_with(home.canonicalize().ok()?) {
        return None;
    }
    let mut cmd = Command::new(&exe);
    cmd.current_dir(exe.parent()?)
        .env_clear()
        .args(["-I", "-B", "-c", ZSTD_READER, sid])
        .arg(limit.to_string())
        .arg(MAX_BATCH.to_string())
        .arg(MAX_LINE.to_string())
        .arg(MAX_ROWS.to_string())
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let root = env::var_os("SystemRoot")?;
        cmd.env("SystemRoot", &root)
            .env("WINDIR", &root)
            .env("PATH", Path::new(&root).join("System32"))
            .creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().ok()?;
    let mut out = child.stdout.take()?.take(MAX_RESPONSE + 1);
    let bytes = std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            out.read_to_end(&mut bytes).ok()?;
            (bytes.len() as u64 <= MAX_RESPONSE).then_some(bytes)
        });
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return reader.join().ok()?,
                Ok(Some(_)) => return None,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    })?;
    let (used, records): (u64, Vec<(bool, Value)>) = serde_json::from_slice(&bytes).ok()?;
    if used > limit || records.len() > MAX_ROWS || (used == 0 && !records.is_empty()) {
        return None;
    }
    let rows = records
        .into_iter()
        .filter_map(|(summary, counters)| clean(&counters, summary))
        .collect();
    Some((used, rows))
}

fn incremental(home: &Path, sid: &str, offset: u64) -> Option<(u64, Vec<Value>)> {
    let path = locate(home, sid)?;
    let mut file = File::open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE || offset >= meta.len() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return None;
        }
    }
    file.seek(SeekFrom::Start(offset)).ok()?;
    let limit = (meta.len() - offset).min(MAX_BATCH);
    if path.extension().is_some_and(|s| s == "zstd") {
        let python = env::var_os("AI_COMPANY_USAGE_PYTHON")?;
        compressed(file, limit, sid, home, Path::new(&python))
    } else {
        plain(file, limit, sid)
    }
}

pub(super) fn read(home: &Path, sid: &str, offset: &mut u64) -> Vec<Value> {
    match incremental(home, sid, *offset) {
        Some((used, rows)) => {
            *offset += used;
            rows
        }
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SID: &str = "85a23d5a-ee00-4489-98a3-0013821554e0";

    fn fixture() -> (PathBuf, PathBuf) {
        let home = env::temp_dir().join(format!("dsh-usage-{}", uuid::Uuid::new_v4()));
        let dir = home.join("sessions").join("--cwd--").join(SID);
        fs::create_dir_all(&dir).unwrap();
        (home, dir)
    }

    #[test]
    fn session_names_are_not_paths() {
        assert!(valid_sid(SID));
        assert!(valid_sid(&format!("session-{SID}")));
        for invalid in [
            "",
            "..",
            "C:\\temp",
            "./session",
            "session-../",
            "not-an-id",
        ] {
            assert!(!valid_sid(invalid));
        }
        assert_eq!(generation("session.v4.jsonl.zstd"), Some((4, true)));
        for invalid in [
            "session.v0.jsonl",
            "session.v04.jsonl",
            "session.v4.jsonl.tmp",
        ] {
            assert_eq!(generation(invalid), None);
        }
    }

    #[test]
    fn plaintext_uses_latest_generation_and_commits_only_whole_records() {
        let (home, dir) = fixture();
        fs::write(dir.join("session.jsonl"), "{}\n").unwrap();
        let log = dir.join("session.v2.jsonl");
        let first = format!(
            "{}\n{}\n",
            json!({"type":"session","id":SID}),
            json!({"type":"assistant/message","data":{"usage":{"outputTokens":4,"note":"private"}}}),
        );
        let next = json!({"type":"assistant/message","data":{"usage":{"inputTokens":9}}});
        fs::write(&log, format!("{first}{next}")).unwrap();
        let mut offset = 0;
        assert_eq!(read(&home, SID, &mut offset), [json!({"outputTokens":4})]);
        assert_eq!(offset, first.len() as u64);
        fs::write(&log, format!("{first}{next}\n")).unwrap();
        assert_eq!(read(&home, SID, &mut offset), [json!({"inputTokens":9})]);
        assert_eq!(offset, log.metadata().unwrap().len());
        assert!(read(&home, SID, &mut offset).is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn summary_counts_toward_usage_without_renumbering_steps_or_billing_context() {
        use super::super::{emit_session_jsonl_usage, RuntimeEvent};
        use std::sync::Mutex;

        let (home, dir) = fixture();
        let log = dir.join("session.jsonl");
        let summary = json!({"type":"compaction/summary","data":{"summary":"private",
            "usage":{"inputTokens":100,"outputTokens":30,"cacheReadTokens":0,"isSummary":false}}});
        let reply = json!({"type":"assistant/message","data":{
            "usage":{"inputTokens":7,"outputTokens":3,"isSummary":true}}});
        let prune = json!({"type":"compaction/prune","data":{"usage":{"inputTokens":777}}});
        fs::write(&log, format!("{summary}\n{prune}\n{reply}\n")).unwrap();
        let events = Mutex::new(Vec::new());
        let mut offset = 0;
        let mut step = 9;
        let mut collect = || {
            emit_session_jsonl_usage(
                &home,
                SID,
                &mut offset,
                &mut step,
                Duration::from_millis(800),
                Some(47000),
                &|ev| {
                    if let RuntimeEvent::StepUsage(u) = ev {
                        events.lock().unwrap().push((
                            u.step,
                            u.usage_kind,
                            u.cache_read_tokens,
                            u.context_used,
                        ));
                    }
                },
            )
        };
        assert_eq!(collect(), (107, 33));
        fs::write(&log, format!("{summary}\n{prune}\n{reply}\n{summary}\n")).unwrap();
        assert_eq!(collect(), (100, 30));
        assert_eq!(collect(), (0, 0));
        assert_eq!(step, 12);
        assert_eq!(
            events.into_inner().unwrap(),
            [
                (9, Some("summary"), Some(0), None),
                (9, Some("assistant"), None, None),
                (10, Some("summary"), Some(0), None),
                (10, Some("unreported"), None, Some(47000)),
                (11, Some("unreported"), None, Some(47000)),
            ]
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn zstd_never_replays_an_already_accounted_frame() {
        use base64::Engine;
        let (home, dir) = fixture();
        let path = dir.join("session.v4.jsonl.zstd");
        // One synthetic assistant usage record, compressed with frame checksum.
        let frame = base64::engine::general_purpose::STANDARD
            .decode("KLUv/SSVNQMAQsYUGZApbXQUSlq0CH61rrJpmDM6Kwo9muv54ASAxbU4FXRUzDWNHpsPTbgE57CAB+MM1+BIXQTzJiLUcJQk4mTIyXy/4zIet4uKwPO+yO7ZjMniTgEFAD4TqOI3kHoUzSg8wiQDYD/AtQ==")
            .unwrap();
        // Summary, non-billable prune, and assistant with spoofed usage markers.
        let mixed = base64::engine::general_purpose::STANDARD
            .decode("KLUv/WRDAMUEAOIIHByANdUBVm9sgmr3/iBESBASFBmW70/fJOYkhVQIRXfrc7yqDF7Jm3azjTG6nmtF97F1AdJwCJuOV86A5BqzdSxH6kARKNGxCPixYymB812aYAV+baUn53rIfU/Ok/M4HnGp1FtjscQom2Lo59oQfhINADs7IGwzFDGAqQmfCI6EbNQjQ0cpBHq8Iw3/aFjFUu8Ji+cZNFks8w==")
            .unwrap();
        let mut data = frame.clone();
        data.extend_from_slice(&mixed);
        fs::write(&path, &data[..data.len() - 2]).unwrap();
        let mut offset = 0;
        let first = read(&home, SID, &mut offset);
        if env::var_os("AI_COMPANY_USAGE_PYTHON").is_some() {
            assert_eq!(
                first,
                [json!({"inputTokens":7,"outputTokens":3,"cacheReadTokens":2})]
            );
            assert_eq!(offset, frame.len() as u64);
            fs::write(&path, &data).unwrap();
            assert_eq!(
                read(&home, SID, &mut offset),
                [
                    json!({"inputTokens":100,"outputTokens":30,"cacheReadTokens":0,"isSummary":true}),
                    json!({"inputTokens":7,"outputTokens":3}),
                ]
            );
            assert_eq!(offset, data.len() as u64);
            assert!(read(&home, SID, &mut offset).is_empty());
        } else {
            assert!(first.is_empty());
            assert_eq!(offset, 0);
        }
        fs::remove_dir_all(home).unwrap();
    }
}
