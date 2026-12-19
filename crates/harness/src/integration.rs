//! Controlled integration workspace orchestration for multi-branch delivery
//! merging, headless build/smoke verification, and reproducible `git_ref` /
//! `manifest` output generation (P0-6).
use crate::{
    artifact_store::{ArtifactStore, CaptureOptions, ManifestRef},
    git_repo::{
        ConflictStrategy, GitRef, MergeOptions, MergeReport, MergeStatus, ProjectGitRepo,
        WorktreeCreateOptions,
    },
    godot::{
        audit_godot_project_references, discover_godot, parse_project_godot_meta,
        verify_godot_project, GodotExecutionMode, GodotReferenceAuditReport,
        GodotVerificationReport, GodotVerifyOptions,
    },
    project_store::validate_identifier,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntegrationBranchInput {
    pub label: String,
    pub commit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntegrationWorkspaceConfig {
    pub slot_id: String,
    pub owner_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    pub branches: Vec<IntegrationBranchInput>,
    pub conflict_strategy: ConflictStrategy,
    pub run_godot_verify: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_to_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_as: Option<String>,
}

impl IntegrationWorkspaceConfig {
    pub fn new(
        slot_id: impl Into<String>,
        owner_id: impl Into<String>,
        branches: Vec<IntegrationBranchInput>,
    ) -> Self {
        Self {
            slot_id: slot_id.into(),
            owner_id: owner_id.into(),
            base_ref: None,
            branches,
            conflict_strategy: ConflictStrategy::AbortAndReport,
            run_godot_verify: true,
            publish_to_target: None,
            publish_as: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntegrationReport {
    pub slot_id: String,
    pub integration_branch: String,
    pub worktree_dir: PathBuf,
    pub base_commit: String,
    pub merged_branches: Vec<MergeReport>,
    pub has_conflicts: bool,
    pub conflicting_branches: Vec<String>,
    pub head_git_ref: GitRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_ref: Option<ManifestRef>,
    pub diff_stat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid_audit: Option<GodotReferenceAuditReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub godot_verify: Option<GodotVerificationReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_commit: Option<String>,
    pub passed: bool,
    pub summary: String,
}

impl IntegrationReport {
    /// Build a compact JSON summary suitable for injecting into an integrator
    /// or reviewer prompt without inlining raw project files.
    pub fn compact_json(&self) -> serde_json::Value {
        let merges: Vec<serde_json::Value> = self
            .merged_branches
            .iter()
            .map(|m| {
                serde_json::json!({
                    "source": m.source_branch,
                    "status": m.status,
                    "merged_commit": m.merged_commit,
                    "conflicting_files": m.conflicting_files,
                    "changed_file_count": m.changed_files.len(),
                })
            })
            .collect();
        let godot = self.godot_verify.as_ref().map(|g| {
            let failed_steps: Vec<serde_json::Value> = g
                .steps
                .iter()
                .filter(|s| !s.passed)
                .map(|s| {
                    serde_json::json!({
                        "step": s.step,
                        "exit_code": s.exit_code,
                        "fatal_errors": s.fatal_errors,
                        "stderr_tail": s.stderr_tail,
                    })
                })
                .collect();
            serde_json::json!({
                "passed": g.passed,
                "godot_version": g.godot_version,
                "summary": g.summary,
                "step_count": g.steps.len(),
                "failed_steps": failed_steps,
            })
        });
        let uid = self.uid_audit.as_ref().map(|u| {
            serde_json::json!({
                "passed": u.passed,
                "uid_count": u.uid_count,
                "errors": u.errors,
            })
        });
        serde_json::json!({
            "slot_id": self.slot_id,
            "integration_branch": self.integration_branch,
            "base_commit": self.base_commit,
            "head_git_ref": self.head_git_ref,
            "manifest_ref": self.manifest_ref,
            "has_conflicts": self.has_conflicts,
            "conflicting_branches": self.conflicting_branches,
            "merges": merges,
            "diff_stat": self.diff_stat,
            "uid_audit": uid,
            "godot_verify": godot,
            "published_commit": self.published_commit,
            "passed": self.passed,
            "summary": self.summary,
        })
    }
}

/// Allocate a controlled integration worktree (`integrate/<slot_id>`), merge
/// all incoming child branches/commits, run objective headless Godot build &
/// smoke checks (when `project.godot` is present), capture a complete directory
/// manifest, and optionally promote/publish to the target main branch.
pub async fn run_controlled_integration(
    repo: &ProjectGitRepo,
    artifact_store: Option<&ArtifactStore>,
    config: &IntegrationWorkspaceConfig,
) -> Result<IntegrationReport> {
    let slot = validate_identifier(&config.slot_id, "集成工作副本标识")?;
    let branch_name = format!("integrate/{slot}");

    let record = match repo.get_worktree(&slot)? {
        Some(existing) if existing.worktree_dir.is_dir() => existing,
        _ => repo.create_worktree(&WorktreeCreateOptions {
            slot_id: slot.clone(),
            branch: branch_name.clone(),
            owner_id: config.owner_id.clone(),
            base_ref: config.base_ref.clone(),
            allowed_prefixes: Vec::new(),
            allow_protected_paths: true,
        })?,
    };

    let base_commit = record.base_commit.clone();
    let mut merged_branches = Vec::new();
    let mut conflicting_branches = Vec::new();

    for input in &config.branches {
        let source_rev = input
            .branch
            .as_deref()
            .filter(|b| repo.resolve_rev(b).ok().as_deref() == Some(input.commit.as_str()))
            .unwrap_or(input.commit.as_str());
        let report = repo
            .merge_into_worktree(
                &slot,
                source_rev,
                config.conflict_strategy,
                Some(&format!(
                    "merge({}): integrate {} ({})",
                    slot, input.label, source_rev
                )),
            )
            .with_context(|| format!("合并子分支 {}（{}）失败", input.label, source_rev))?;
        let conflicted = matches!(
            report.status,
            MergeStatus::ConflictedAborted | MergeStatus::ConflictedPendingResolution
        );
        if conflicted {
            conflicting_branches.push(format!(
                "{}: {}",
                input.label,
                report.conflicting_files.join(", ")
            ));
        }
        merged_branches.push(report);
        if conflicted && config.conflict_strategy == ConflictStrategy::KeepForResolution {
            // Stop further merges while the worktree holds conflict markers for resolution.
            break;
        }
    }

    let has_conflicts = !conflicting_branches.is_empty();
    let head_commit = repo.resolve_rev(&record.branch)?;
    let diff_stat = repo
        .diff_stat_between(&base_commit, &head_commit)
        .unwrap_or_default()
        .trim()
        .to_owned();

    let mut uid_audit = None;
    let mut godot_verify = None;
    let mut verify_ok = true;

    if !has_conflicts && record.worktree_dir.join("project.godot").is_file() {
        let meta_lock = parse_project_godot_meta(&record.worktree_dir)
            .ok()
            .and_then(|m| m.version_lock);
        if config.run_godot_verify {
            if let Ok(godot) = discover_godot(None, &[], meta_lock.as_deref()).await {
                let rep = verify_godot_project(
                    &godot,
                    &record.worktree_dir,
                    &GodotExecutionMode::Direct,
                    &GodotVerifyOptions {
                        version_lock: meta_lock,
                        check_uid_integrity: true,
                        check_all_gd_scripts: true,
                        logic_scripts: Vec::new(),
                        run_main_scene: true,
                        main_scene_quit_after: 5,
                        step_timeout: std::time::Duration::from_secs(60),
                    },
                )
                .await?;
                verify_ok = rep.passed;
                godot_verify = Some(rep);
            } else {
                let audit = audit_godot_project_references(&record.worktree_dir, None)?;
                verify_ok = audit.passed;
                uid_audit = Some(audit);
            }
        } else {
            let audit = audit_godot_project_references(&record.worktree_dir, None)?;
            verify_ok = audit.passed;
            uid_audit = Some(audit);
        }
    }

    let manifest_ref = if !has_conflicts {
        if let Some(store) = artifact_store {
            let mf = store
                .capture_directory(&record.worktree_dir, &CaptureOptions::default())
                .context("捕获集成工作区目录快照失败")?;
            Some(mf.to_ref())
        } else {
            None
        }
    } else {
        None
    };

    let passed = !has_conflicts && verify_ok;
    let mut published_commit = None;
    let mut final_commit = head_commit.clone();
    let mut final_branch = record.branch.clone();

    if passed {
        if let Some(target_branch) = config.publish_to_target.as_deref() {
            let mut mopts = MergeOptions::into_main(&record.branch);
            mopts.target_branch = Some(target_branch.to_owned());
            mopts.enforce_ownership = false;
            mopts.publish_as = config.publish_as.clone();
            mopts.published_by = Some(config.owner_id.clone());
            let promoted = repo.merge_branch(&mopts)?;
            if let Some(sha) = promoted.merged_commit {
                final_commit = sha.clone();
                final_branch = target_branch.to_owned();
                if config.publish_as.is_some() {
                    published_commit = Some(sha);
                }
            }
        } else if let Some(pub_name) = config.publish_as.as_deref() {
            let pub_rec = repo.publish_commit(
                pub_name,
                &head_commit,
                Some(record.branch.clone()),
                &config.owner_id,
                Some("controlled integration release".into()),
            )?;
            published_commit = Some(pub_rec.commit);
        }
    }

    let summary = if has_conflicts {
        format!(
            "集成工作区合并存在冲突（{}），已保留基线与冲突报告等待消解或退回",
            conflicting_branches.join("；")
        )
    } else if !verify_ok {
        let detail = godot_verify
            .as_ref()
            .map(|g| g.summary.clone())
            .or_else(|| uid_audit.as_ref().map(|u| u.errors.join("；")))
            .unwrap_or_else(|| "自动化校验未通过".into());
        format!("分支已合并但集成校验失败：{detail}")
    } else {
        format!(
            "受控集成成功：已合并 {} 个分支，产出提交 {}（{}）",
            merged_branches.len(),
            &final_commit[..final_commit.len().min(12)],
            final_branch
        )
    };

    let head_git_ref = GitRef::new(final_commit, Some(final_branch), Some(summary.clone()));

    Ok(IntegrationReport {
        slot_id: slot,
        integration_branch: record.branch,
        worktree_dir: record.worktree_dir,
        base_commit,
        merged_branches,
        has_conflicts,
        conflicting_branches,
        head_git_ref,
        manifest_ref,
        diff_stat,
        uid_audit,
        godot_verify,
        published_commit,
        passed,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        git_repo::{
            CommitWorktreeOptions, GodotSkeletonSpec, LargeAssetMode, LargeAssetPolicy,
            ReconstructionAuth,
        },
        godot::sync_godot_imports,
        project_store::{ProjectQuota, ProjectStore},
    };
    use std::{collections::BTreeMap, env, fs};

    #[tokio::test]
    async fn controlled_integration_merges_two_branches_verifies_and_publishes() {
        let root = env::temp_dir().join(format!(
            "ai-company-integrate-e2e-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = ProjectStore::new(root.clone(), ProjectQuota::default()).unwrap();
        let (layout, _, _) = store
            .init_or_open("int_game", Some("Integration Game"), Some("4.8"))
            .unwrap();
        let repo = ProjectGitRepo::from_layout(&layout).unwrap();
        let art_store = ArtifactStore::new(layout.artifacts_dir.clone()).unwrap();

        let mut owners = BTreeMap::new();
        owners.insert("dev_combat".into(), vec!["scripts/combat".into()]);
        owners.insert("dev_audio".into(), vec!["scripts/audio".into()]);
        let skeleton = GodotSkeletonSpec {
            project_name: "IntegratedGame".into(),
            godot_version_lock: "4.8".into(),
            skeleton_owner: "lead".into(),
            large_asset_policy: LargeAssetPolicy {
                mode: LargeAssetMode::Direct,
                ..LargeAssetPolicy::default()
            },
            module_owners: owners,
            ..GodotSkeletonSpec::default()
        };
        repo.init_godot_skeleton(&skeleton).unwrap();

        let wt1 = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "dev_combat".into(),
                branch: "feat/combat".into(),
                owner_id: "dev_combat".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts/combat".into()],
                allow_protected_paths: false,
            })
            .unwrap();
        let wt2 = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "dev_audio".into(),
                branch: "feat/audio".into(),
                owner_id: "dev_audio".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts/audio".into()],
                allow_protected_paths: false,
            })
            .unwrap();

        fs::create_dir_all(wt1.worktree_dir.join("scripts/combat")).unwrap();
        fs::write(
            wt1.worktree_dir.join("scripts/combat/damage.gd"),
            "extends RefCounted\nstatic func calc(base: int, crit: bool) -> int:\n\treturn base * 2 if crit else base\n",
        )
        .unwrap();
        if let Ok(godot) = discover_godot(None, &[], Some("4.8")).await {
            let sync1 = sync_godot_imports(
                &godot,
                &wt1.worktree_dir,
                &GodotExecutionMode::Direct,
                std::time::Duration::from_secs(45),
            )
            .await
            .unwrap();
            assert!(sync1.passed);
        }
        let c1 = repo
            .commit_worktree(
                "dev_combat",
                &CommitWorktreeOptions {
                    message: "feat(combat): damage calculator".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();

        fs::create_dir_all(wt2.worktree_dir.join("scripts/audio")).unwrap();
        fs::write(
            wt2.worktree_dir.join("scripts/audio/sfx.gd"),
            "extends RefCounted\nstatic func volume_db(level: float) -> float:\n\treturn clampf(level, -40.0, 0.0)\n",
        )
        .unwrap();
        if let Ok(godot) = discover_godot(None, &[], Some("4.8")).await {
            let sync2 = sync_godot_imports(
                &godot,
                &wt2.worktree_dir,
                &GodotExecutionMode::Direct,
                std::time::Duration::from_secs(45),
            )
            .await
            .unwrap();
            assert!(sync2.passed);
        }
        let c2 = repo
            .commit_worktree(
                "dev_audio",
                &CommitWorktreeOptions {
                    message: "feat(audio): sfx helper".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();

        let mut cfg = IntegrationWorkspaceConfig::new(
            "int_release_1",
            "tech_lead",
            vec![
                IntegrationBranchInput {
                    label: "combat".into(),
                    commit: c1.git_ref.commit.clone(),
                    branch: c1.git_ref.branch.clone(),
                },
                IntegrationBranchInput {
                    label: "audio".into(),
                    commit: c2.git_ref.commit.clone(),
                    branch: c2.git_ref.branch.clone(),
                },
            ],
        );
        cfg.publish_to_target = Some("main".into());
        cfg.publish_as = Some("release_v1".into());

        let report = run_controlled_integration(&repo, Some(&art_store), &cfg)
            .await
            .unwrap();
        assert!(report.passed, "integration failed: {}", report.summary);
        assert!(!report.has_conflicts);
        assert_eq!(report.merged_branches.len(), 2);
        assert!(report.manifest_ref.is_some());
        assert!(report.published_commit.is_some());
        assert!(report.diff_stat.contains("damage.gd"));
        assert!(report.diff_stat.contains("sfx.gd"));

        // Verify reconstructed integrated commit contains both merged modules.
        let qa_dir = root.join("qa_integrated");
        repo.reconstruct_commit(
            report.published_commit.as_deref().unwrap(),
            &qa_dir,
            &ReconstructionAuth::PublishedOnly,
        )
        .unwrap();
        assert!(qa_dir.join("scripts/combat/damage.gd").is_file());
        assert!(qa_dir.join("scripts/audio/sfx.gd").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn controlled_integration_catches_broken_gdscript_and_blocks_publish() {
        let Ok(_godot) = discover_godot(None, &[], Some("4.8")).await else {
            return;
        };
        let root = env::temp_dir().join(format!(
            "ai-company-integrate-fail-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = ProjectStore::new(root.clone(), ProjectQuota::default()).unwrap();
        let (layout, _, _) = store
            .init_or_open("int_bad", Some("Bad Game"), Some("4.8"))
            .unwrap();
        let repo = ProjectGitRepo::from_layout(&layout).unwrap();
        let skeleton = GodotSkeletonSpec {
            large_asset_policy: LargeAssetPolicy {
                mode: LargeAssetMode::Direct,
                ..LargeAssetPolicy::default()
            },
            ..GodotSkeletonSpec::default()
        };
        repo.init_godot_skeleton(&skeleton).unwrap();

        let wt = repo
            .create_worktree(&WorktreeCreateOptions {
                slot_id: "dev_broken".into(),
                branch: "feat/broken-script".into(),
                owner_id: "dev_broken".into(),
                base_ref: None,
                allowed_prefixes: vec!["scripts/broken".into()],
                allow_protected_paths: false,
            })
            .unwrap();
        fs::create_dir_all(wt.worktree_dir.join("scripts/broken")).unwrap();
        fs::write(
            wt.worktree_dir.join("scripts/broken/bad.gd"),
            "extends Node\nfunc boom() -> void:\n\tvar x: int = \"wrong_type\"\n\tprint(x)\n",
        )
        .unwrap();
        let c = repo
            .commit_worktree(
                "dev_broken",
                &CommitWorktreeOptions {
                    message: "feat: broken gdscript".into(),
                    ..CommitWorktreeOptions::default()
                },
            )
            .unwrap();

        let mut cfg = IntegrationWorkspaceConfig::new(
            "int_bad_run",
            "tech_lead",
            vec![IntegrationBranchInput {
                label: "broken".into(),
                commit: c.git_ref.commit,
                branch: c.git_ref.branch,
            }],
        );
        cfg.publish_to_target = Some("main".into());
        cfg.publish_as = Some("should_not_publish".into());

        let report = run_controlled_integration(&repo, None, &cfg).await.unwrap();
        assert!(
            !report.passed,
            "broken GDScript must fail integration verification"
        );
        assert!(
            report.published_commit.is_none(),
            "failed integration must NEVER promote/publish to main"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
