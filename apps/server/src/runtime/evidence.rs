//! Shared bounded evidence builder for both `review` (`ReadOnlyInspect`) and
//! `assess_delivery` (post-execution self-assessment).
//!
//! Replaces raw inline file dumping with structured, strictly bounded evidence:
//! - Git commit diffs (`git show --stat` + bounded text patch excerpt)
//! - Directory manifest summaries (file counts, extension breakdown, sample paths)
//! - Submitted logs and test output
//! - Multi-format visual previews (SVG renders + PNG/JPEG previews & image artifacts)
use super::*;
use ai_company_harness::vision;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

const MAX_INLINE_VALUE_CHARS: usize = 1024;
const MAX_INLINE_TOTAL_CHARS: usize = 6144;
const PAGE_CHARS: usize = 16_384;
const MAX_DIFF_PATCH_BYTES: usize = 4096;
const MAX_LOG_EXCERPT_CHARS: usize = 2048;
const MAX_EVIDENCE_IMAGES: usize = 4;
const MAX_SAMPLE_PATHS: usize = 32;

pub(super) struct EvidenceBundle {
    pub outputs_summary: serde_json::Map<String, Value>,
    pub test_logs: Vec<Value>,
    pub images: Vec<RuntimeImage>,
    pub written_files: Vec<String>,
    pub preview_files: Vec<String>,
    pub unavailable: Vec<String>,
    pub is_engineering_delivery: bool,
    // Private to a single assessment. Never serialize the underlying texts,
    // file store, or paths into the assessment or the external review.
    texts: BTreeMap<String, TextSource>,
    pub(super) read_rounds: usize,
}

enum TextSource {
    Inline(String),
    Artifact(ArtifactStore, ArtifactRef),
}

impl TextSource {
    fn read(&self) -> Result<Cow<'_, str>> {
        match self {
            Self::Inline(text) => Ok(Cow::Borrowed(text)),
            Self::Artifact(store, reference) => {
                // Only a previously verified output can supply a digest.
                // Recheck the bytes on every read, never the current workspace.
                let bytes = store.read_blob_bytes(&reference.sha256)?;
                ensure!(bytes.len() as u64 == reference.size_bytes);
                Ok(Cow::Owned(String::from_utf8(bytes)?))
            }
        }
    }
}

impl EvidenceBundle {
    /// A request can name only outputs captured for this assessment. A path,
    /// hash, or arbitrary reference in the answer never grants access.
    pub(super) fn pages(&self, request: &Value) -> Result<Vec<Value>> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Range {
            key: String,
            #[serde(default)]
            offset: usize,
            limit: Option<usize>,
        }
        let items = request.as_array().context("pages 应为数组")?;
        ensure!((1..=8).contains(&items.len()), "每次可查看 1 至 8 段正文");
        let share = PAGE_CHARS / items.len();
        items
            .iter()
            .map(|item| {
                let Range { key, offset, limit } = serde_json::from_value(item.clone())
                    .context("请使用交付项名称和非负整数偏移")?;
                let source = self.texts.get(&key).context("该交付项没有可核验的正文")?;
                let text = source.read().context("未能核验本次提交的正文")?;
                let total = text.chars().count();
                ensure!(offset < total && limit != Some(0), "偏移超出正文或长度为零");
                let count = limit.unwrap_or(share).min(share).min(total - offset);
                let end = offset + count;
                Ok(json!({"key":key, "offset":offset, "total_chars":total,
                "text":text.chars().skip(offset).take(count).collect::<String>(),
                "next_offset":(end < total).then_some(end)}))
            })
            .collect()
    }

    pub(super) fn summary_json(&self) -> Value {
        json!({
            "is_engineering_delivery": self.is_engineering_delivery,
            "outputs_summary": self.outputs_summary,
            "test_logs": self.test_logs,
            "preview_count": self.images.len(),
            "preview_files": self.preview_files,
        })
    }
}

pub(super) async fn build_evidence_bundle(
    outputs: &serde_json::Map<String, Value>,
    artifact_store: Option<&ArtifactStore>,
    git_repo: Option<&ProjectGitRepo>,
    snapshot_root: Option<&Path>,
) -> Result<EvidenceBundle> {
    build(outputs, artifact_store, git_repo, snapshot_root, false).await
}

/// Unlike a reviewer, the self-check has no tools to inspect a snapshot.
pub(super) async fn assessment_bundle(
    outputs: &serde_json::Map<String, Value>,
    artifact_store: Option<&ArtifactStore>,
    git_repo: Option<&ProjectGitRepo>,
) -> Result<EvidenceBundle> {
    build(outputs, artifact_store, git_repo, None, true).await
}

pub(super) async fn inspection_bundle(
    outputs: &serde_json::Map<String, Value>,
    artifact_store: Option<&ArtifactStore>,
    snapshot_root: Option<&Path>,
) -> Result<EvidenceBundle> {
    build(outputs, artifact_store, None, snapshot_root, true).await
}

async fn build(
    outputs: &serde_json::Map<String, Value>,
    artifact_store: Option<&ArtifactStore>,
    git_repo: Option<&ProjectGitRepo>,
    snapshot_root: Option<&Path>,
    include_text: bool,
) -> Result<EvidenceBundle> {
    let ephemeral_guard = if snapshot_root.is_none() {
        let dir = env::temp_dir().join(format!(
            "ai-company-evidence-{}",
            ai_company_domain::EmploymentId::generate()
                .into_uuid()
                .simple()
        ));
        std::fs::create_dir_all(&dir).context("create temp evidence dir")?;
        Some(TempDirGuard(dir))
    } else {
        None
    };
    let work_root = snapshot_root
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ephemeral_guard.as_ref().unwrap().0.clone());
    let submitted_dir = work_root.join("submitted");
    let preview_dir = work_root.join("_preview");
    std::fs::create_dir_all(&submitted_dir).context("create submitted evidence dir")?;

    let mut outputs_summary = serde_json::Map::new();
    let mut test_logs = Vec::new();
    let mut images = Vec::new();
    let mut written_files = Vec::new();
    let mut preview_files = Vec::new();
    let mut unavailable = Vec::new();
    let mut inline_chars = 0usize;
    let mut texts = BTreeMap::new();
    let mut lengths = Vec::new();
    let mut is_engineering_delivery = false;

    for (idx, (key, value)) in outputs.iter().enumerate() {
        let safe_name = sanitize_snapshot_name(key, idx);

        // The review sees the frozen commit only. Never reconstruct a worker's
        // repository on the host or take the snapshot ID from the model.
        let receipt = if workspace::isolated() && matches_kind(value, "git_ref") {
            let store = artifact_store.context("missing isolated artifact store")?;
            Some(workspace::isolated_git::evidence(store, value).context("invalid Git receipt")?)
        } else {
            None
        };
        let reference = value;
        let value = receipt.as_ref().unwrap_or(reference);
        // 1. Directory manifest reference
        if matches_kind(value, "manifest") {
            let mut available = false;
            is_engineering_delivery = true;
            let meta_name = format!("{safe_name}.manifest.json");
            let _ = std::fs::write(
                submitted_dir.join(&meta_name),
                serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
            );
            written_files.push(format!("submitted/{meta_name}"));

            let mut summary = value.clone();
            if let (Some(store), Ok(mref)) = (
                artifact_store,
                serde_json::from_value::<ManifestRef>(value.clone()),
            ) {
                if let Ok(full_mf) = store.load_manifest(&mref.manifest_id) {
                    let mut ext_counts: BTreeMap<String, u64> = BTreeMap::new();
                    for entry in &full_mf.entries {
                        let ext = Path::new(&entry.path)
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| format!(".{}", e.to_ascii_lowercase()))
                            .unwrap_or_else(|| "(no_ext)".into());
                        *ext_counts.entry(ext).or_insert(0) += 1;
                    }
                    let sample_paths: Vec<String> = full_mf
                        .entries
                        .iter()
                        .take(MAX_SAMPLE_PATHS)
                        .map(|e| e.path.clone())
                        .collect();
                    summary = json!({
                        "ref_type": "manifest",
                        "manifest_id": full_mf.manifest_id,
                        "root_sha256": full_mf.root_sha256,
                        "file_count": full_mf.file_count,
                        "total_bytes": full_mf.total_bytes,
                        "binary_file_count": full_mf.binary_file_count,
                        "extension_counts": ext_counts,
                        "sample_paths": sample_paths,
                    });
                }

                let mat_dir = submitted_dir.join(&safe_name);
                let materialized = store.materialize_manifest(&mref.manifest_id, &mat_dir);
                if receipt.is_some() {
                    ensure!(
                        materialized.is_ok(),
                        "unable to materialize isolated commit"
                    );
                    summary["git_ref"] = reference.clone();
                    let meta_name = format!("{safe_name}.git_ref.json");
                    std::fs::write(
                        submitted_dir.join(&meta_name),
                        serde_json::to_vec(reference)?,
                    )?;
                    written_files.push(format!("submitted/{meta_name}"));
                }
                if materialized.is_ok() {
                    available = true;
                    written_files.push(format!(
                        "submitted/{safe_name}/ ({} files, {} bytes)",
                        mref.file_count, mref.total_bytes
                    ));
                    collect_screenshots_from_dir(
                        &mat_dir,
                        &format!("submitted/{safe_name}"),
                        &mut images,
                        &mut preview_files,
                    );
                    collect_log_files_from_dir(&mat_dir, &mut test_logs);
                }
            }
            if !available {
                unavailable.push(key.clone());
            }
            outputs_summary.insert(key.clone(), summary);
            continue;
        }

        // 2. Git commit reference
        if matches_kind(value, "git_ref") {
            is_engineering_delivery = true;
            let meta_name = format!("{safe_name}.git_ref.json");
            let _ = std::fs::write(
                submitted_dir.join(&meta_name),
                serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
            );
            written_files.push(format!("submitted/{meta_name}"));

            let mut summary = value.clone();
            if let (Some(repo), Ok(gref)) =
                (git_repo, serde_json::from_value::<GitRef>(value.clone()))
            {
                let diff_stat = repo
                    .commit_diff_summary(&gref.commit)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let diff_patch = repo
                    .commit_diff_patch(&gref.commit, MAX_DIFF_PATCH_BYTES)
                    .unwrap_or_default();
                if !diff_stat.is_empty() {
                    let stat_name = format!("{safe_name}.diff_stat.txt");
                    let _ = std::fs::write(submitted_dir.join(&stat_name), &diff_stat);
                    written_files.push(format!("submitted/{stat_name}"));
                }
                if !diff_patch.is_empty() {
                    let patch_name = format!("{safe_name}.diff.patch");
                    let _ = std::fs::write(submitted_dir.join(&patch_name), &diff_patch);
                    written_files.push(format!("submitted/{patch_name}"));
                }

                let mat_dir = submitted_dir.join(&safe_name);
                let mut reconstructed_files = None;
                if let Ok(rec) = repo.reconstruct_commit(
                    &gref.commit,
                    &mat_dir,
                    &ReconstructionAuth::AuthorizedReviewer {
                        expected_commit: gref.commit.clone(),
                    },
                ) {
                    reconstructed_files = Some(rec.file_count);
                    written_files.push(format!(
                        "submitted/{safe_name}/ (git_ref {}, {} files)",
                        rec.commit, rec.file_count
                    ));
                    collect_screenshots_from_dir(
                        &mat_dir,
                        &format!("submitted/{safe_name}"),
                        &mut images,
                        &mut preview_files,
                    );
                    collect_log_files_from_dir(&mat_dir, &mut test_logs);
                }
                summary = json!({
                    "ref_type": "git_ref",
                    "commit": gref.commit,
                    "branch": gref.branch,
                    "repo": gref.repo,
                    "summary": gref.summary,
                    "file_count": reconstructed_files,
                    "diff_stat": diff_stat,
                    "diff_excerpt": diff_patch,
                });
            }
            outputs_summary.insert(key.clone(), summary);
            continue;
        }

        // 3. Single binary/file artifact reference
        if matches_kind(value, "artifact") {
            let mut available = false;
            is_engineering_delivery = true;
            let mut summary = value.clone();
            // Only the verified snapshot can supply an excerpt.
            if let Some(fields) = summary.as_object_mut() {
                fields.remove("text_excerpt");
            }
            let meta_name = format!("{safe_name}.artifact.json");
            let _ = std::fs::write(
                submitted_dir.join(&meta_name),
                serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string()),
            );
            written_files.push(format!("submitted/{meta_name}"));
            if let (Some(store), Ok(aref)) = (
                artifact_store,
                serde_json::from_value::<ArtifactRef>(value.clone()),
            ) {
                let dst = submitted_dir.join(&safe_name);
                if store.materialize_artifact_to_path(&aref, &dst).is_ok() {
                    available = true;
                    written_files
                        .push(format!("submitted/{safe_name} ({} bytes)", aref.size_bytes));
                    // A submitted media_type can be missing or inaccurate.
                    // Use the store's own metadata and the verified snapshot.
                    if include_text
                        && aref.size_bytes <= 8 * 1024 * 1024
                        && store.load_artifact(&aref.artifact_id).is_ok_and(|a| {
                            a.is_utf8
                                && (a.media_type.starts_with("text/")
                                    || a.media_type == "application/json")
                        })
                    {
                        if let Ok(text) = std::fs::read_to_string(&dst) {
                            if !text.contains('\0') {
                                lengths.push((text.chars().count(), key));
                                texts.insert(
                                    key.clone(),
                                    TextSource::Artifact(store.clone(), aref.clone()),
                                );
                            }
                        }
                    }
                    let is_img = matches!(
                        aref.media_type.as_deref(),
                        Some("image/png" | "image/jpeg" | "image/webp")
                    ) || is_image_path(Path::new(&aref.path));
                    if is_img
                        && images.len() < MAX_EVIDENCE_IMAGES
                        && aref.size_bytes <= 8 * 1024 * 1024
                    {
                        if let Ok(img) = vision::read_image_as_runtime_image(&dst) {
                            if !images
                                .iter()
                                .any(|existing| existing.base64_data == img.base64_data)
                            {
                                images.push(img);
                                preview_files
                                    .push(format!("submitted/{safe_name} ({})", aref.path));
                            }
                        }
                    }
                }
            }
            if !available {
                unavailable.push(key.clone());
            }
            outputs_summary.insert(key.clone(), summary);
            continue;
        }

        // 4. Inline scalar / text / SVG output
        let text = match value.as_str() {
            Some(s) => s.to_owned(),
            None => value.to_string(),
        };
        let _ = std::fs::write(submitted_dir.join(&safe_name), &text);
        written_files.push(format!("submitted/{safe_name}"));

        let is_svg = value.as_str().is_some_and(ai_company_harness::is_svg);
        if is_svg && images.len() < MAX_EVIDENCE_IMAGES {
            let png_name = format!("{safe_name}.png");
            let png_path = preview_dir.join(&png_name);
            let svg_owned = text.clone();
            let png_path_clone = png_path.clone();
            let rendered = tokio::task::spawn_blocking(move || {
                vision::render_svg_to_png_file(&svg_owned, &png_path_clone)
            })
            .await?;
            if rendered.is_ok() {
                if let Ok(img) = vision::read_image_as_runtime_image(&png_path) {
                    images.push(img);
                    preview_files.push(format!("_preview/{png_name}"));
                }
            }
        }

        // Delay allocation until all direct texts and verified attachments are
        // known. Inline reports already get a tail here, not a second log copy.
        if include_text && value.is_string() {
            lengths.push((text.chars().count(), key));
            outputs_summary.insert(
                key.clone(),
                json!({
                    "ref_type":"inline_summary","size_bytes":text.len(),"is_svg":is_svg
                }),
            );
            texts.insert(key.clone(), TextSource::Inline(text));
            continue;
        }

        // External reviewers can open the full file in the review snapshot.
        let compact = if value.is_i64() || value.is_boolean() {
            value.clone()
        } else if let Some(s) = value.as_str() {
            let chars = s.chars().count();
            if chars <= MAX_INLINE_VALUE_CHARS && inline_chars + chars <= MAX_INLINE_TOTAL_CHARS {
                inline_chars += chars;
                Value::String(s.to_owned())
            } else {
                if key.to_ascii_lowercase().contains("log")
                    || key.to_ascii_lowercase().contains("report")
                {
                    test_logs.push(json!({
                        "source": key,
                        "size_bytes": s.len(),
                        "tail": tail_chars(s, MAX_LOG_EXCERPT_CHARS),
                    }));
                }
                let preview: String = s.chars().take(240).collect();
                let omitted = s.len() - preview.len();
                let mut summary = json!({"preview":if omitted > 0 { format!("{preview}...") } else { preview }, "omitted_bytes":omitted});
                summary["ref_type"] = json!("inline_summary");
                summary["snapshot_path"] = json!(format!("submitted/{safe_name}"));
                summary["size_bytes"] = json!(s.len());
                summary["is_svg"] = json!(is_svg);
                summary
            }
        } else {
            let serialized = value.to_string();
            if serialized.len() <= MAX_INLINE_VALUE_CHARS {
                value.clone()
            } else {
                json!({
                    "ref_type": "inline_summary",
                    "snapshot_path": format!("submitted/{safe_name}"),
                    "size_bytes": serialized.len(),
                })
            }
        };
        outputs_summary.insert(key.clone(), compact);
    }

    // Satisfy short items first. Redistribute each unused share among the
    // remaining texts, regardless of output order or storage format.
    lengths.sort_unstable();
    let mut remaining = MAX_INLINE_TOTAL_CHARS;
    let mut read_rounds = 0;
    let count = lengths.len();
    for (index, (length, key)) in lengths.into_iter().enumerate() {
        let share = length.min(remaining / (count - index));
        remaining -= share;
        if length > share {
            // Enough full pages to inspect every omitted text, plus room to
            // correct a request or compare passages without an infinite loop.
            read_rounds += length.div_ceil(PAGE_CHARS);
        }
        let source = &texts[key];
        let text = source.read()?;
        let summary = &mut outputs_summary[key];
        match source {
            TextSource::Artifact(..) => {
                summary["text_excerpt"] = text_excerpt(&text, length, share);
            }
            TextSource::Inline(_) if length == share && length <= MAX_INLINE_VALUE_CHARS => {
                *summary = json!(text);
            }
            TextSource::Inline(_) => {
                let Value::Object(fields) = text_excerpt(&text, length, share) else {
                    unreachable!()
                };
                summary.as_object_mut().unwrap().extend(fields);
            }
        }
    }
    Ok(EvidenceBundle {
        texts,
        read_rounds: if read_rounds > 0 { read_rounds + 2 } else { 0 },
        outputs_summary,
        test_logs,
        images,
        written_files,
        unavailable,
        preview_files,
        is_engineering_delivery,
    })
}

fn is_image_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp"
        )
    })
}

fn screenshot_priority(rel_lower: &str) -> u8 {
    if rel_lower.contains("screenshot")
        || rel_lower.contains("capture")
        || rel_lower.contains("preview")
        || rel_lower.contains("frame")
        || rel_lower.contains("render")
    {
        0
    } else {
        1
    }
}

fn collect_screenshots_from_dir(
    dir: &Path,
    label_prefix: &str,
    images: &mut Vec<RuntimeImage>,
    preview_files: &mut Vec<String>,
) {
    if images.len() >= MAX_EVIDENCE_IMAGES {
        return;
    }
    let mut candidates: Vec<(u8, String, PathBuf)> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if ft.is_dir() {
                if matches!(name_str.as_ref(), ".git" | "_shared" | "_inputs" | "_tmp") {
                    continue;
                }
                stack.push(p);
                continue;
            }
            if ft.is_file() && is_image_path(&p) {
                if let Ok(meta) = entry.metadata() {
                    if meta.len() > 0 && meta.len() <= 8 * 1024 * 1024 {
                        if let Ok(rel) = p.strip_prefix(dir) {
                            let rel_str = rel.to_string_lossy().replace('\\', "/");
                            let prio = screenshot_priority(&rel_str.to_ascii_lowercase());
                            candidates.push((prio, rel_str, p));
                        }
                    }
                }
            }
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (_, rel, path) in candidates {
        if images.len() >= MAX_EVIDENCE_IMAGES {
            break;
        }
        if let Ok(img) = vision::read_image_as_runtime_image(&path) {
            if !images
                .iter()
                .any(|existing| existing.base64_data == img.base64_data)
            {
                images.push(img);
                preview_files.push(format!("{label_prefix}/{rel}"));
            }
        }
    }
}

fn collect_log_files_from_dir(dir: &Path, test_logs: &mut Vec<Value>) {
    if test_logs.len() >= 4 {
        return;
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if ft.is_dir() {
                if matches!(name_str.as_ref(), ".git" | "_shared" | "_inputs" | "_tmp") {
                    continue;
                }
                stack.push(p);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let lower = name_str.to_ascii_lowercase();
            let is_log = lower.ends_with(".log")
                || ((lower.contains("test")
                    || lower.contains("verify")
                    || lower.contains("build"))
                    && (lower.ends_with(".txt") || lower.ends_with(".json")));
            if !is_log {
                continue;
            }
            if test_logs.len() >= 4 {
                break;
            }
            if let Ok(content) = std::fs::read_to_string(&p) {
                let rel = p
                    .strip_prefix(dir)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/");
                test_logs.push(json!({
                    "source": rel,
                    "size_bytes": content.len(),
                    "tail": tail_chars(&content, MAX_LOG_EXCERPT_CHARS),
                }));
            }
        }
    }
}

fn text_excerpt(text: &str, count: usize, limit: usize) -> Value {
    if count <= limit {
        return json!({"preview":text, "omitted_bytes":0});
    }
    let head: String = text.chars().take(limit.div_ceil(2)).collect();
    let tail: String = text.chars().skip(count - limit / 2).collect();
    json!({"preview":head, "tail":tail, "omitted_bytes":text.len()-head.len()-tail.len(),
        "total_chars":count, "next_offset":limit.div_ceil(2), "tail_offset":count-limit/2})
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_owned();
    }
    trimmed.chars().skip(count - max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn text_evidence_uses_verified_bytes_and_a_shared_character_budget() {
        let guard = TempDirGuard(env::temp_dir().join(format!("check-{}", uuid::Uuid::new_v4())));
        let store = ArtifactStore::new(guard.0.clone()).unwrap();
        let text = format!("目标{}尚未实测", "文".repeat(MAX_INLINE_TOTAL_CHARS));
        let file = store.capture_bytes("plan.md", text.as_bytes()).unwrap();
        let mut wrong = file.clone();
        wrong.sha256 = "0".repeat(64);
        let mut outputs = json!({"a":"一行","b":wrong,"c":file,"d":text});
        // Media metadata is optional on the wire. Only the store is trusted.
        outputs["c"].as_object_mut().unwrap().remove("media_type");
        outputs["b"]["text_excerpt"] = json!("未经验证的内容");
        let bundle = assessment_bundle(outputs.as_object().unwrap(), Some(&store), None)
            .await
            .unwrap();
        let summary = &bundle.outputs_summary;
        assert!(summary["b"].get("text_excerpt").is_none());
        let excerpt = &summary["c"]["text_excerpt"];
        assert!(excerpt["preview"].as_str().unwrap().starts_with("目标"));
        assert!(excerpt["tail"].as_str().unwrap().ends_with("尚未实测"));
        let share = (MAX_INLINE_TOTAL_CHARS - 2) / 2;
        assert_eq!(excerpt["omitted_bytes"], text.len() - share * 3);
        assert_eq!(summary["d"]["omitted_bytes"], excerpt["omitted_bytes"]);
        assert_eq!(summary["d"]["preview"], excerpt["preview"]);
        assert_eq!(summary["d"]["tail"], excerpt["tail"]);
        assert!(bundle.pages(&json!([{"key":"b"}])).is_err());
        let pages = bundle.pages(&json!([{"key":"c"},{"key":"d"}])).unwrap();
        assert_eq!(pages[0]["text"], text);
        assert_eq!(pages[1]["text"], text);
        let review = build_evidence_bundle(outputs.as_object().unwrap(), Some(&store), None, None)
            .await
            .unwrap();
        assert!(review.outputs_summary["c"].get("text_excerpt").is_none());
        assert_eq!(
            review.outputs_summary["d"]["omitted_bytes"],
            text.len() - 240 * 3
        );
        assert!(review.pages(&json!([{"key":"c"}])).is_err());
    }

    #[tokio::test]
    async fn writer_and_timeline_share_the_preview_and_can_be_read_together_in_either_order() {
        let script = format!("{}转折{}", "景".repeat(2870), "尾".repeat(2869));
        let timeline = format!("{}🪟{}", "帧".repeat(3116), "秒".repeat(3116));
        for (first, second) in [(&script, &timeline), (&timeline, &script)] {
            let outputs = json!({"a":first, "b":second});
            let bundle = assessment_bundle(outputs.as_object().unwrap(), None, None)
                .await
                .unwrap();
            assert!(bundle.read_rounds > 0);
            let summary = bundle.summary_json().to_string();
            assert!(!summary.contains("转折") && !summary.contains('🪟'));
            let pages = bundle.pages(&json!([{"key":"a"},{"key":"b"}])).unwrap();
            for (index, key, original) in [(0, "a", first), (1, "b", second)] {
                let item = &bundle.outputs_summary[key];
                assert_eq!(item["next_offset"], 1536);
                assert_eq!(item["tail_offset"], original.chars().count() - 1536);
                assert_eq!(pages[index]["text"], *original);
                assert!(pages[index]["next_offset"].is_null());
                let middle = bundle
                    .pages(&json!([{"key":key, "offset":item["next_offset"],
                    "limit":original.chars().count() - 3072}]))
                    .unwrap();
                assert_eq!(middle[0]["next_offset"], item["tail_offset"]);
                let recovered = format!(
                    "{}{}{}",
                    item["preview"].as_str().unwrap(),
                    middle[0]["text"].as_str().unwrap(),
                    item["tail"].as_str().unwrap()
                );
                assert_eq!(recovered, *original);
            }
        }
    }

    #[tokio::test]
    async fn reads_are_bounded_and_use_only_exact_verified_output_keys() {
        let guard = TempDirGuard(env::temp_dir().join(format!("read-{}", uuid::Uuid::new_v4())));
        let store = ArtifactStore::new(guard.0.clone()).unwrap();
        let first = store.capture_bytes("a.txt", "甲🪟乙".as_bytes()).unwrap();
        let second = store.capture_bytes("b.txt", "另一版".as_bytes()).unwrap();
        let outputs = json!({"a/同名":first,"b/同名":second,"log":"序".repeat(PAGE_CHARS+3)});
        let bundle = assessment_bundle(outputs.as_object().unwrap(), Some(&store), None)
            .await
            .unwrap();
        assert!(bundle.test_logs.is_empty());
        let pages = bundle
            .pages(&json!([{"key":"a/同名","offset":1,"limit":1},{"key":"b/同名"}]))
            .unwrap();
        assert_eq!(pages[0]["text"], "🪟");
        assert_eq!(pages[0]["next_offset"], 2);
        assert_eq!(pages[1]["text"], "另一版");
        let page = bundle
            .pages(&json!([{"key":"log","limit":999999}]))
            .unwrap();
        assert_eq!(page[0]["next_offset"], PAGE_CHARS);
        let tail = bundle
            .pages(&json!([{"key":"log","offset":PAGE_CHARS}]))
            .unwrap();
        assert_eq!(tail[0]["text"], "序序序");
        for invalid in [
            json!([]),
            json!([{"key":"同名"}]),
            json!([{"key":"../a.txt"}]),
            json!([{"key":"log","path":"a.txt"}]),
            json!([{"key":"log","limit":0}]),
            json!([{"key":"log","offset":true}]),
            json!([{"key":"log","offset":-1}]),
            json!([{"key":"a/同名","offset":3}]),
            json!([{"key":"log","offset":u64::MAX}]),
        ] {
            assert!(bundle.pages(&invalid).is_err());
        }
    }
}
