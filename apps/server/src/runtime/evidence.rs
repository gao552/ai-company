//! Shared bounded evidence builder for both `review` (`ReadOnlyInspect`) and
//! `assess_delivery` (post-execution self-assessment).
//!
//! Replaces raw inline file dumping with structured, strictly bounded evidence:
//! - Git commit diffs (`git show --stat` + bounded text patch excerpt)
//! - Directory manifest summaries (file counts, extension breakdown, sample paths)
//! - Automated verification & test logs (Godot headless import/UID/GDScript/scene checks + log files)
//! - Multi-format visual previews (SVG renders + PNG/JPEG game screenshots & image artifacts)
use super::*;
use ai_company_harness::godot::{
    audit_godot_project_references, discover_godot, parse_project_godot_meta, verify_godot_project,
    GodotExecutionMode, GodotVerifyOptions,
};
use std::collections::BTreeMap;
use std::path::Path;

const MAX_INLINE_VALUE_CHARS: usize = 1024;
const MAX_INLINE_TOTAL_CHARS: usize = 6144;
const MAX_DIFF_PATCH_BYTES: usize = 4096;
const MAX_LOG_EXCERPT_CHARS: usize = 2048;
const MAX_EVIDENCE_IMAGES: usize = 4;
const MAX_SAMPLE_PATHS: usize = 32;

pub(super) struct EvidenceBundle {
    pub outputs_summary: serde_json::Map<String, Value>,
    pub automated_checks: Vec<Value>,
    pub test_logs: Vec<Value>,
    pub images: Vec<RuntimeImage>,
    pub written_files: Vec<String>,
    pub preview_files: Vec<String>,
    pub is_engineering_delivery: bool,
}

impl EvidenceBundle {
    pub(super) fn summary_json(&self) -> Value {
        json!({
            "is_engineering_delivery": self.is_engineering_delivery,
            "outputs_summary": self.outputs_summary,
            "automated_checks": self.automated_checks,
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
    run_godot_headless: bool,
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
    let checks_dir = work_root.join("_checks");
    std::fs::create_dir_all(&submitted_dir).context("create submitted evidence dir")?;

    let mut outputs_summary = serde_json::Map::new();
    let mut automated_checks = Vec::new();
    let mut test_logs = Vec::new();
    let mut images = Vec::new();
    let mut written_files = Vec::new();
    let mut preview_files = Vec::new();
    let mut inline_chars = 0usize;
    let mut is_engineering_delivery = false;
    let mut godot_checked = false;

    for (idx, (key, value)) in outputs.iter().enumerate() {
        let safe_name = sanitize_snapshot_name(key, idx);

        // 1. Directory manifest reference
        if matches_kind(value, "manifest") {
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
                    let mut has_project_godot = false;
                    for entry in &full_mf.entries {
                        if entry.path == "project.godot" {
                            has_project_godot = true;
                        }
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
                        "has_project_godot": has_project_godot,
                        "extension_counts": ext_counts,
                        "sample_paths": sample_paths,
                    });
                }

                let mat_dir = submitted_dir.join(&safe_name);
                if store
                    .materialize_manifest(&mref.manifest_id, &mat_dir)
                    .is_ok()
                {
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
                    if !godot_checked && mat_dir.join("project.godot").is_file() {
                        godot_checked = true;
                        if let Some(check_val) = run_godot_evidence_check(
                            &mat_dir,
                            &checks_dir,
                            &safe_name,
                            run_godot_headless,
                            &mut written_files,
                        )
                        .await
                        {
                            automated_checks.push(check_val);
                        }
                    }
                }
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
                    if !godot_checked && mat_dir.join("project.godot").is_file() {
                        godot_checked = true;
                        if let Some(check_val) = run_godot_evidence_check(
                            &mat_dir,
                            &checks_dir,
                            &safe_name,
                            run_godot_headless,
                            &mut written_files,
                        )
                        .await
                        {
                            automated_checks.push(check_val);
                        }
                    }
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
            is_engineering_delivery = true;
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
                    written_files
                        .push(format!("submitted/{safe_name} ({} bytes)", aref.size_bytes));
                    let is_img = matches!(
                        aref.media_type.as_deref(),
                        Some("image/png" | "image/jpeg" | "image/webp")
                    ) || is_image_path(Path::new(&aref.path));
                    if is_img
                        && images.len() < MAX_EVIDENCE_IMAGES
                        && aref.size_bytes <= 8 * 1024 * 1024
                    {
                        if let Ok(img) = dsh::read_image_as_runtime_image(&dst) {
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
            outputs_summary.insert(key.clone(), value.clone());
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
                dsh::render_svg_to_png_file(&svg_owned, &png_path_clone)
            })
            .await?;
            if rendered.is_ok() {
                if let Ok(img) = dsh::read_image_as_runtime_image(&png_path) {
                    images.push(img);
                    preview_files.push(format!("_preview/{png_name}"));
                }
            }
        }

        // Compact bounded summary so huge inline files never overflow review/assessment prompts.
        let compact = if value.is_i64() || value.is_boolean() {
            value.clone()
        } else if let Some(s) = value.as_str() {
            let chars = s.chars().count();
            if chars <= MAX_INLINE_VALUE_CHARS && inline_chars + chars <= MAX_INLINE_TOTAL_CHARS {
                inline_chars += chars;
                Value::String(s.to_owned())
            } else {
                let preview: String = s.chars().take(240).collect();
                let omitted = s.len().saturating_sub(preview.len());
                if key.to_ascii_lowercase().contains("log")
                    || key.to_ascii_lowercase().contains("report")
                {
                    test_logs.push(json!({
                        "source": key,
                        "size_bytes": s.len(),
                        "tail": tail_chars(s, MAX_LOG_EXCERPT_CHARS),
                    }));
                }
                json!({
                    "ref_type": "inline_summary",
                    "snapshot_path": format!("submitted/{safe_name}"),
                    "size_bytes": s.len(),
                    "omitted_bytes": omitted,
                    "is_svg": is_svg,
                    "preview": if omitted > 0 { format!("{preview}...") } else { preview },
                })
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

    Ok(EvidenceBundle {
        outputs_summary,
        automated_checks,
        test_logs,
        images,
        written_files,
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
                if matches!(
                    name_str.as_ref(),
                    ".git" | ".godot" | "_shared" | "_inputs" | "_tmp"
                ) {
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
        if let Ok(img) = dsh::read_image_as_runtime_image(&path) {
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
                if matches!(
                    name_str.as_ref(),
                    ".git" | ".godot" | "_shared" | "_inputs" | "_tmp"
                ) {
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

async fn run_godot_evidence_check(
    project_dir: &Path,
    checks_dir: &Path,
    label: &str,
    run_headless: bool,
    written_files: &mut Vec<String>,
) -> Option<Value> {
    let _ = std::fs::create_dir_all(checks_dir);
    let meta_lock = parse_project_godot_meta(project_dir)
        .ok()
        .and_then(|m| m.version_lock);

    if run_headless {
        if let Ok(godot) = discover_godot(None, &[], meta_lock.as_deref()).await {
            if let Ok(report) = verify_godot_project(
                &godot,
                project_dir,
                &GodotExecutionMode::Direct,
                &GodotVerifyOptions {
                    version_lock: meta_lock,
                    check_uid_integrity: true,
                    check_all_gd_scripts: true,
                    logic_scripts: Vec::new(),
                    run_main_scene: true,
                    main_scene_quit_after: 5,
                    step_timeout: Duration::from_secs(45),
                },
            )
            .await
            {
                let check_file = format!("{label}_godot_verify.json");
                let _ = std::fs::write(
                    checks_dir.join(&check_file),
                    serde_json::to_string_pretty(&report).unwrap_or_default(),
                );
                written_files.push(format!("_checks/{check_file}"));
                let failed: Vec<Value> = report
                    .steps
                    .iter()
                    .filter(|s| !s.passed)
                    .map(|s| {
                        json!({
                            "step": s.step,
                            "exit_code": s.exit_code,
                            "fatal_errors": s.fatal_errors,
                            "stderr_tail": tail_chars(&s.stderr_tail, 600),
                        })
                    })
                    .collect();
                return Some(json!({
                    "kind": "godot_headless_verify",
                    "target": label,
                    "godot_version": report.godot_version,
                    "passed": report.passed,
                    "summary": report.summary,
                    "step_count": report.steps.len(),
                    "failed_steps": failed,
                }));
            }
        }
    }

    // Fallback: always run fast static `.import` / `uid://` / `res://` audit.
    if let Ok(audit) = audit_godot_project_references(project_dir, None) {
        let check_file = format!("{label}_godot_uid_audit.json");
        let _ = std::fs::write(
            checks_dir.join(&check_file),
            serde_json::to_string_pretty(&audit).unwrap_or_default(),
        );
        written_files.push(format!("_checks/{check_file}"));
        return Some(json!({
            "kind": "godot_static_uid_audit",
            "target": label,
            "passed": audit.passed,
            "uid_count": audit.uid_count,
            "errors": audit.errors,
        }));
    }
    None
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_owned();
    }
    trimmed.chars().skip(count - max_chars).collect()
}
