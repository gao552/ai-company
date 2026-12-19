//! Controlled integration workspace orchestration for multi-branch delivery
//! merging and reproducible `git_ref` /
//! `manifest` output generation (P0-6).
use crate::{
    artifact_store::{ArtifactStore, CaptureOptions, ManifestRef},
    git_repo::{
        ConflictStrategy, GitRef, MergeOptions, MergeReport, MergeStatus, ProjectGitRepo,
        WorktreeCreateOptions,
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
            "published_commit": self.published_commit,
            "passed": self.passed,
            "summary": self.summary,
        })
    }
}

/// Allocate a controlled integration worktree (`integrate/<slot_id>`), merge
/// all incoming child branches/commits, capture a complete directory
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

    let passed = !has_conflicts;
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
    } else {
        format!(
            "已合并 {} 个分支，提交 {}，未执行项目功能验证",
            merged_branches.len(),
            final_commit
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
        published_commit,
        passed,
        summary,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        git_repo::{CommitWorktreeOptions, OwnershipPolicy, ReconstructionAuth},
        project_store::{ProjectQuota, ProjectStore},
    };
    use std::{collections::BTreeMap, env, fs};

    #[tokio::test]
    async fn controlled_integration_merges_and_publishes_without_implicit_checks() {
        let root = env::temp_dir().join(format!(
            "ai-company-integrate-e2e-{}",
            uuid::Uuid::new_v4().simple()
        ));
        let store = ProjectStore::new(root.clone(), ProjectQuota::default()).unwrap();
        let (layout, _, _) = store.init_or_open("int_team", Some("Team")).unwrap();
        let repo = ProjectGitRepo::from_layout(&layout).unwrap();
        let art_store = ArtifactStore::new(layout.artifacts_dir.clone()).unwrap();

        let mut owners = BTreeMap::new();
        owners.insert("dev_combat".into(), vec!["scripts/combat".into()]);
        owners.insert("dev_audio".into(), vec!["scripts/audio".into()]);
        let policy = OwnershipPolicy {
            module_owners: owners,
            ..Default::default()
        };
        repo.commit_custom_baseline(&policy, "Initial").unwrap();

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
        assert!(report.summary.contains("未执行项目功能验证"));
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
}
