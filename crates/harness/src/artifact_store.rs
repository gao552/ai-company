//! Content-addressed binary artifact store and immutable directory snapshot
//! manifests.
//!
//! Guarantees:
//! - Preserves exact relative paths (POSIX `/`), byte sizes, and SHA-256 digests.
//! - Supports arbitrary binary files (PNG, GLB, TTF/OTF, WAV/OGG, PCK, etc.)
//!   and large projects (>128 files, >4 MiB single file, >16 MiB total).
//! - NEVER silently drops real project files due to file count, size, or
//!   non-UTF-8 encoding; only explicitly configured runtime/VCS/cache directories
//!   are excluded and recorded in `skipped_ignored`.
//! - Fails closed on unsafe relative paths, unreadable files, symlinks (by
//!   default), quota overflow, or checksum mismatch during verification /
//!   materialization.
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const CHUNK_SIZE: usize = 64 * 1024;
const DEFAULT_SAMPLE_PATHS: usize = 16;

pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    "_shared",
    "_tmp",
    "_inputs",
    ".git",
    ".godot",
    "node_modules",
    "__pycache__",
];

#[derive(Clone, Debug)]
pub struct CaptureOptions {
    pub ignored_dirs: Vec<String>,
    pub max_total_bytes: Option<u64>,
    pub allow_symlinks: bool,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            ignored_dirs: DEFAULT_IGNORED_DIRS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            max_total_bytes: None,
            allow_symlinks: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub is_utf8: bool,
    pub media_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryManifest {
    pub schema_version: u32,
    pub manifest_id: String,
    pub root_sha256: String,
    pub file_count: u64,
    pub total_bytes: u64,
    pub binary_file_count: u64,
    pub created_at_epoch_s: u64,
    pub entries: Vec<ManifestEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_ignored: Vec<String>,
}

impl DirectoryManifest {
    pub fn to_ref(&self) -> ManifestRef {
        ManifestRef {
            ref_type: "manifest".to_owned(),
            manifest_id: self.manifest_id.clone(),
            root_sha256: self.root_sha256.clone(),
            file_count: self.file_count,
            total_bytes: self.total_bytes,
            binary_file_count: self.binary_file_count,
            sample_paths: self
                .entries
                .iter()
                .take(DEFAULT_SAMPLE_PATHS)
                .map(|e| e.path.clone())
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestRef {
    pub ref_type: String,
    pub manifest_id: String,
    pub root_sha256: String,
    pub file_count: u64,
    pub total_bytes: u64,
    #[serde(default)]
    pub binary_file_count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sample_paths: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub ref_type: String,
    pub artifact_id: String,
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredArtifact {
    pub schema_version: u32,
    pub artifact_id: String,
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub is_utf8: bool,
    pub media_type: String,
    pub created_at_epoch_s: u64,
}

impl StoredArtifact {
    pub fn to_ref(&self) -> ArtifactRef {
        ArtifactRef {
            ref_type: "artifact".to_owned(),
            artifact_id: self.artifact_id.clone(),
            path: self.path.clone(),
            size_bytes: self.size_bytes,
            sha256: self.sha256.clone(),
            media_type: Some(self.media_type.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub manifest_id: String,
    pub root_sha256: String,
    pub verified_files: u64,
    pub verified_bytes: u64,
    pub binary_files: u64,
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializeReport {
    pub manifest_id: String,
    pub root_sha256: String,
    pub dest_dir: PathBuf,
    pub written_files: u64,
    pub written_bytes: u64,
    pub binary_files: u64,
}

#[derive(Clone, Debug)]
pub struct ArtifactStore {
    root: PathBuf,
}

impl ArtifactStore {
    pub fn new(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(root.join("blobs"))
            .with_context(|| format!("无法创建制品 blob 目录：{}", root.display()))?;
        fs::create_dir_all(root.join("manifests"))
            .with_context(|| format!("无法创建制品 manifest 目录：{}", root.display()))?;
        fs::create_dir_all(root.join("artifacts"))
            .with_context(|| format!("无法创建单文件制品索引目录：{}", root.display()))?;
        Ok(Self { root })
    }

    pub fn from_env_or(fallback: PathBuf) -> Result<Self> {
        let root = env::var("AI_COMPANY_ARTIFACTS_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or(fallback);
        Self::new(root)
    }

    /// Resolve the default artifact store paired with a workspace root.
    /// When `workspace_root` is `<project>/worktrees` (P0-3 layout), automatically
    /// pairs with `<project>/artifacts`.
    pub fn for_workspace_root(workspace_root: &Path) -> Result<Self> {
        if let Ok(explicit) = env::var("AI_COMPANY_ARTIFACTS_ROOT") {
            if !explicit.trim().is_empty() {
                return Self::new(PathBuf::from(explicit.trim()));
            }
        }
        let fallback = if workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("worktrees"))
        {
            workspace_root
                .parent()
                .map(|p| p.join("artifacts"))
                .unwrap_or_else(|| workspace_root.join("_artifacts"))
        } else {
            workspace_root.join("_artifacts")
        };
        Self::new(fallback)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn blob_path(&self, sha256: &str) -> Result<PathBuf> {
        validate_sha256(sha256)?;
        Ok(self.root.join("blobs").join(&sha256[..2]).join(sha256))
    }

    pub fn manifest_path(&self, manifest_id: &str) -> Result<PathBuf> {
        validate_store_id(manifest_id, "manifest_id")?;
        Ok(self
            .root
            .join("manifests")
            .join(format!("{manifest_id}.json")))
    }

    pub fn artifact_meta_path(&self, artifact_id: &str) -> Result<PathBuf> {
        validate_store_id(artifact_id, "artifact_id")?;
        Ok(self
            .root
            .join("artifacts")
            .join(format!("{artifact_id}.json")))
    }

    /// Capture an entire directory tree (text + binary, arbitrary file count and
    /// sizes) into the content-addressed blob store and persist an immutable
    /// `DirectoryManifest`. Never silently drops project files.
    pub fn capture_directory(
        &self,
        src_dir: &Path,
        options: &CaptureOptions,
    ) -> Result<DirectoryManifest> {
        ensure!(src_dir.is_dir(), "待捕获目录不存在：{}", src_dir.display());
        let mut entries_map: BTreeMap<String, ManifestEntry> = BTreeMap::new();
        let mut skipped_ignored = Vec::new();
        let mut total_bytes = 0u64;
        let mut binary_file_count = 0u64;

        let mut stack = vec![src_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut dir_entries: Vec<_> = fs::read_dir(&dir)
                .with_context(|| format!("读取目录失败：{}", dir.display()))?
                .collect::<std::io::Result<Vec<_>>>()
                .with_context(|| format!("遍历目录项失败：{}", dir.display()))?;
            dir_entries.sort_by_key(|e| e.file_name());

            for entry in dir_entries {
                let path = entry.path();
                let rel = path
                    .strip_prefix(src_dir)
                    .with_context(|| format!("计算相对路径失败：{}", path.display()))?;
                let rel_str = normalize_rel_path(rel)?;
                let ft = entry
                    .file_type()
                    .with_context(|| format!("读取文件类型失败：{rel_str}"))?;

                if ft.is_symlink() {
                    if options.allow_symlinks {
                        continue;
                    }
                    bail!("目录快照拒绝符号链接，避免越界或静默丢弃：{rel_str}");
                }

                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if ft.is_dir() {
                    if options
                        .ignored_dirs
                        .iter()
                        .any(|ig| ig == name_str.as_ref())
                    {
                        skipped_ignored.push(format!("{rel_str}/"));
                        continue;
                    }
                    stack.push(path);
                    continue;
                }

                if !ft.is_file() {
                    bail!("目录快照遇到非常规文件项：{rel_str}");
                }

                let meta = entry
                    .metadata()
                    .with_context(|| format!("读取文件元数据失败：{rel_str}"))?;
                let projected = total_bytes.saturating_add(meta.len());
                if let Some(limit) = options.max_total_bytes {
                    ensure!(
                        projected <= limit,
                        "目录快照总大小超配额（{projected} > {limit} 字节），拒绝截断或丢弃文件：{rel_str}"
                    );
                }

                let ingested = self.ingest_file(&path)?;
                total_bytes = total_bytes.saturating_add(ingested.size_bytes);
                if !ingested.is_utf8 {
                    binary_file_count += 1;
                }
                let media_type = guess_media_type(&rel_str, ingested.is_utf8).to_owned();
                entries_map.insert(
                    rel_str.clone(),
                    ManifestEntry {
                        path: rel_str,
                        size_bytes: ingested.size_bytes,
                        sha256: ingested.sha256,
                        is_utf8: ingested.is_utf8,
                        media_type,
                    },
                );
            }
        }

        let entries: Vec<ManifestEntry> = entries_map.into_values().collect();
        skipped_ignored.sort();
        let root_sha256 = compute_root_sha256(&entries);
        let manifest_id = format!("mf_{}", &root_sha256[..24]);
        let manifest = DirectoryManifest {
            schema_version: 1,
            manifest_id: manifest_id.clone(),
            root_sha256,
            file_count: entries.len() as u64,
            total_bytes,
            binary_file_count,
            created_at_epoch_s: now_epoch_s(),
            entries,
            skipped_ignored,
        };

        let target = self.manifest_path(&manifest_id)?;
        write_json_atomic(&target, &manifest)?;
        Ok(manifest)
    }

    /// Capture a single file (text or binary, arbitrary size) relative to `base_dir`
    /// and persist its artifact descriptor.
    pub fn capture_file(&self, base_dir: &Path, rel_path: &str) -> Result<ArtifactRef> {
        let normalized = validate_rel_path_str(rel_path)?;
        let full =
            safe_join(base_dir, &normalized).ok_or_else(|| anyhow!("非法相对路径：{rel_path}"))?;
        let meta = fs::symlink_metadata(&full)
            .with_context(|| format!("制品文件不存在或无法读取：{normalized}"))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_file(),
            "制品必须是工作区内的常规文件：{normalized}"
        );
        let ingested = self.ingest_file(&full)?;
        let media_type = guess_media_type(&normalized, ingested.is_utf8).to_owned();
        let mut id_hasher = Sha256::new();
        id_hasher.update(normalized.as_bytes());
        id_hasher.update([0u8]);
        id_hasher.update(ingested.sha256.as_bytes());
        let id_hex = format!("{:x}", id_hasher.finalize());
        let artifact_id = format!("art_{}", &id_hex[..24]);

        let stored = StoredArtifact {
            schema_version: 1,
            artifact_id: artifact_id.clone(),
            path: normalized,
            size_bytes: ingested.size_bytes,
            sha256: ingested.sha256,
            is_utf8: ingested.is_utf8,
            media_type,
            created_at_epoch_s: now_epoch_s(),
        };
        let meta_path = self.artifact_meta_path(&artifact_id)?;
        write_json_atomic(&meta_path, &stored)?;
        Ok(stored.to_ref())
    }

    /// Capture raw bytes directly as a single artifact.
    pub fn capture_bytes(&self, rel_path: &str, bytes: &[u8]) -> Result<ArtifactRef> {
        let normalized = validate_rel_path_str(rel_path)?;
        let ingested = self.ingest_bytes(bytes)?;
        let media_type = guess_media_type(&normalized, ingested.is_utf8).to_owned();
        let mut id_hasher = Sha256::new();
        id_hasher.update(normalized.as_bytes());
        id_hasher.update([0u8]);
        id_hasher.update(ingested.sha256.as_bytes());
        let id_hex = format!("{:x}", id_hasher.finalize());
        let artifact_id = format!("art_{}", &id_hex[..24]);

        let stored = StoredArtifact {
            schema_version: 1,
            artifact_id: artifact_id.clone(),
            path: normalized,
            size_bytes: ingested.size_bytes,
            sha256: ingested.sha256,
            is_utf8: ingested.is_utf8,
            media_type,
            created_at_epoch_s: now_epoch_s(),
        };
        let meta_path = self.artifact_meta_path(&artifact_id)?;
        write_json_atomic(&meta_path, &stored)?;
        Ok(stored.to_ref())
    }

    pub fn load_manifest(&self, manifest_id: &str) -> Result<DirectoryManifest> {
        let path = self.manifest_path(manifest_id)?;
        let raw = fs::read(&path)
            .with_context(|| format!("读取目录清单失败（{manifest_id}）：{}", path.display()))?;
        let manifest: DirectoryManifest = serde_json::from_slice(&raw)
            .with_context(|| format!("解析目录清单 JSON 失败：{manifest_id}"))?;
        ensure!(
            manifest.manifest_id == manifest_id,
            "目录清单 ID 不匹配：期望 {manifest_id}，实际 {}",
            manifest.manifest_id
        );
        let expected_root = compute_root_sha256(&manifest.entries);
        ensure!(
            manifest.root_sha256 == expected_root,
            "目录清单根校验值不匹配（可能被篡改）：期望 {expected_root}，实际 {}",
            manifest.root_sha256
        );
        ensure!(
            manifest.file_count == manifest.entries.len() as u64,
            "目录清单文件数量不一致"
        );
        Ok(manifest)
    }

    pub fn load_artifact(&self, artifact_id: &str) -> Result<StoredArtifact> {
        let path = self.artifact_meta_path(artifact_id)?;
        let raw = fs::read(&path)
            .with_context(|| format!("读取制品元数据失败（{artifact_id}）：{}", path.display()))?;
        let artifact: StoredArtifact = serde_json::from_slice(&raw)
            .with_context(|| format!("解析制品元数据失败：{artifact_id}"))?;
        ensure!(
            artifact.artifact_id == artifact_id,
            "制品 ID 不匹配：期望 {artifact_id}，实际 {}",
            artifact.artifact_id
        );
        validate_sha256(&artifact.sha256)?;
        let _ = validate_rel_path_str(&artifact.path)?;
        Ok(artifact)
    }

    /// Verify a stored `ArtifactRef` against the blob store (existence, byte size,
    /// and SHA-256 digest).
    pub fn verify_artifact_ref(&self, art: &ArtifactRef) -> Result<()> {
        ensure!(art.ref_type == "artifact", "无效制品引用类型");
        let stored = self.load_artifact(&art.artifact_id)?;
        ensure!(
            stored.sha256 == art.sha256
                && stored.size_bytes == art.size_bytes
                && stored.path == art.path,
            "制品引用与存储元数据不一致：{}",
            art.artifact_id
        );
        let blob = self.blob_path(&art.sha256)?;
        verify_file_digest(&blob, art.size_bytes, &art.sha256)
            .with_context(|| format!("制品 blob 校验失败：{}", art.artifact_id))
    }

    /// Verify every blob in a `DirectoryManifest` (existence, exact byte size,
    /// and exact SHA-256 digest).
    pub fn verify_manifest(&self, manifest_id: &str) -> Result<VerificationReport> {
        let manifest = self.load_manifest(manifest_id)?;
        let mut verified_bytes = 0u64;
        let mut binary_files = 0u64;
        for entry in &manifest.entries {
            let _ = validate_rel_path_str(&entry.path)?;
            let blob = self.blob_path(&entry.sha256)?;
            verify_file_digest(&blob, entry.size_bytes, &entry.sha256)
                .with_context(|| format!("清单 {manifest_id} 中的文件校验失败：{}", entry.path))?;
            verified_bytes = verified_bytes.saturating_add(entry.size_bytes);
            if !entry.is_utf8 {
                binary_files += 1;
            }
        }
        ensure!(
            verified_bytes == manifest.total_bytes,
            "清单 {manifest_id} 总字节数不一致"
        );
        Ok(VerificationReport {
            manifest_id: manifest.manifest_id,
            root_sha256: manifest.root_sha256,
            verified_files: manifest.entries.len() as u64,
            verified_bytes,
            binary_files,
            ok: true,
        })
    }

    /// Extract a full `DirectoryManifest` to `dest_dir`, verifying every single
    /// file's size and SHA-256 digest while writing.
    pub fn materialize_manifest(
        &self,
        manifest_id: &str,
        dest_dir: &Path,
    ) -> Result<MaterializeReport> {
        let manifest = self.load_manifest(manifest_id)?;
        fs::create_dir_all(dest_dir)
            .with_context(|| format!("无法创建目标还原目录：{}", dest_dir.display()))?;
        let mut written_bytes = 0u64;
        let mut binary_files = 0u64;
        for entry in &manifest.entries {
            let rel = validate_rel_path_str(&entry.path)?;
            let dst =
                safe_join(dest_dir, &rel).ok_or_else(|| anyhow!("清单包含不安全路径：{rel}"))?;
            let blob = self.blob_path(&entry.sha256)?;
            copy_and_verify_file(&blob, &dst, entry.size_bytes, &entry.sha256)
                .with_context(|| format!("还原清单文件失败：{rel}"))?;
            written_bytes = written_bytes.saturating_add(entry.size_bytes);
            if !entry.is_utf8 {
                binary_files += 1;
            }
        }
        Ok(MaterializeReport {
            manifest_id: manifest.manifest_id,
            root_sha256: manifest.root_sha256,
            dest_dir: dest_dir.to_path_buf(),
            written_files: manifest.entries.len() as u64,
            written_bytes,
            binary_files,
        })
    }

    /// Extract a single `ArtifactRef` to `dest_path` (verifying exact SHA-256 and
    /// byte length).
    pub fn materialize_artifact_to_path(&self, art: &ArtifactRef, dest_path: &Path) -> Result<()> {
        self.verify_artifact_ref(art)?;
        let blob = self.blob_path(&art.sha256)?;
        copy_and_verify_file(&blob, dest_path, art.size_bytes, &art.sha256)
            .with_context(|| format!("还原单文件制品失败：{}", art.artifact_id))
    }

    /// Extract a single `ArtifactRef` under `dest_dir/<art.path>`.
    pub fn materialize_artifact_in_dir(
        &self,
        art: &ArtifactRef,
        dest_dir: &Path,
    ) -> Result<PathBuf> {
        let rel = validate_rel_path_str(&art.path)?;
        let dst =
            safe_join(dest_dir, &rel).ok_or_else(|| anyhow!("制品包含不安全相对路径：{rel}"))?;
        self.materialize_artifact_to_path(art, &dst)?;
        Ok(dst)
    }

    /// Verify that `dir` on disk matches every path, byte length, and SHA-256 in
    /// `manifest_id` with zero missing or extra deliverable files.
    pub fn verify_directory_matches_manifest(
        &self,
        dir: &Path,
        manifest_id: &str,
        options: &CaptureOptions,
    ) -> Result<VerificationReport> {
        let manifest = self.load_manifest(manifest_id)?;
        let expected: BTreeMap<&str, &ManifestEntry> = manifest
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e))
            .collect();
        let mut seen = BTreeMap::<String, u64>::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(cur) = stack.pop() {
            for entry in fs::read_dir(&cur)? {
                let entry = entry?;
                let path = entry.path();
                let rel = normalize_rel_path(path.strip_prefix(dir)?)?;
                let ft = entry.file_type()?;
                if ft.is_symlink() {
                    if options.allow_symlinks {
                        continue;
                    }
                    bail!("校验目录包含非法符号链接：{rel}");
                }
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if ft.is_dir() {
                    if options
                        .ignored_dirs
                        .iter()
                        .any(|ig| ig == name_str.as_ref())
                    {
                        continue;
                    }
                    stack.push(path);
                    continue;
                }
                let Some(exp) = expected.get(rel.as_str()) else {
                    bail!("目录包含清单外多余文件：{rel}");
                };
                verify_file_digest(&path, exp.size_bytes, &exp.sha256)
                    .with_context(|| format!("目录文件与清单不一致：{rel}"))?;
                seen.insert(rel, exp.size_bytes);
            }
        }
        ensure!(
            seen.len() == expected.len(),
            "目录缺少清单中的文件：期望 {} 个，实际 {} 个",
            expected.len(),
            seen.len()
        );
        Ok(VerificationReport {
            manifest_id: manifest.manifest_id,
            root_sha256: manifest.root_sha256,
            verified_files: manifest.file_count,
            verified_bytes: manifest.total_bytes,
            binary_files: manifest.binary_file_count,
            ok: true,
        })
    }

    pub fn read_blob_bytes(&self, sha256: &str) -> Result<Vec<u8>> {
        let path = self.blob_path(sha256)?;
        let bytes = fs::read(&path).with_context(|| format!("读取制品 blob 失败：{sha256}"))?;
        let actual = format!("{:x}", Sha256::digest(&bytes));
        ensure!(
            actual == sha256,
            "制品 blob 校验和不匹配：期望 {sha256}，实际 {actual}"
        );
        Ok(bytes)
    }

    fn ingest_file(&self, src_path: &Path) -> Result<IngestedBlob> {
        let mut reader = File::open(src_path)
            .with_context(|| format!("打开文件失败：{}", src_path.display()))?;
        let tmp_path = self
            .root
            .join("blobs")
            .join(format!(".tmp_{}", uuid::Uuid::new_v4().simple()));
        let mut tmp_file = File::create(&tmp_path)
            .with_context(|| format!("创建临时 blob 失败：{}", tmp_path.display()))?;

        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut hasher = Sha256::new();
        let mut size_bytes = 0u64;
        let mut utf8 = StreamingUtf8Checker::default();

        let read_res: Result<()> = (|| {
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let chunk = &buf[..n];
                hasher.update(chunk);
                utf8.feed(chunk);
                tmp_file.write_all(chunk)?;
                size_bytes = size_bytes.saturating_add(n as u64);
            }
            tmp_file.flush()?;
            Ok(())
        })();
        drop(tmp_file);
        if let Err(err) = read_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }

        let sha256 = format!("{:x}", hasher.finalize());
        let is_utf8 = utf8.finish();
        self.commit_blob(&tmp_path, &sha256, size_bytes)?;
        Ok(IngestedBlob {
            sha256,
            size_bytes,
            is_utf8,
        })
    }

    fn ingest_bytes(&self, bytes: &[u8]) -> Result<IngestedBlob> {
        let sha256 = format!("{:x}", Sha256::digest(bytes));
        let size_bytes = bytes.len() as u64;
        let mut utf8 = StreamingUtf8Checker::default();
        utf8.feed(bytes);
        let is_utf8 = utf8.finish();

        let target = self.blob_path(&sha256)?;
        if target.is_file()
            && fs::metadata(&target).map(|m| m.len()).unwrap_or(u64::MAX) == size_bytes
        {
            return Ok(IngestedBlob {
                sha256,
                size_bytes,
                is_utf8,
            });
        }

        let tmp_path = self
            .root
            .join("blobs")
            .join(format!(".tmp_{}", uuid::Uuid::new_v4().simple()));
        fs::write(&tmp_path, bytes)
            .with_context(|| format!("写入临时 blob 失败：{}", tmp_path.display()))?;
        self.commit_blob(&tmp_path, &sha256, size_bytes)?;
        Ok(IngestedBlob {
            sha256,
            size_bytes,
            is_utf8,
        })
    }

    fn commit_blob(&self, tmp_path: &Path, sha256: &str, size_bytes: u64) -> Result<()> {
        let target = self.blob_path(sha256)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        if target.is_file()
            && fs::metadata(&target).map(|m| m.len()).unwrap_or(u64::MAX) == size_bytes
        {
            let _ = fs::remove_file(tmp_path);
            return Ok(());
        }
        if let Err(err) = fs::rename(tmp_path, &target) {
            // Concurrent writer may have already placed the identical blob.
            if target.is_file()
                && fs::metadata(&target).map(|m| m.len()).unwrap_or(u64::MAX) == size_bytes
            {
                let _ = fs::remove_file(tmp_path);
                return Ok(());
            }
            let _ = fs::remove_file(tmp_path);
            return Err(err).with_context(|| format!("落盘 blob 失败：{sha256}"));
        }
        Ok(())
    }
}

struct IngestedBlob {
    sha256: String,
    size_bytes: u64,
    is_utf8: bool,
}

/// Validates UTF-8 (without NUL bytes) across arbitrary streaming chunk boundaries.
#[derive(Default)]
struct StreamingUtf8Checker {
    valid: bool,
    initialized: bool,
    carry: Vec<u8>,
}

impl StreamingUtf8Checker {
    fn feed(&mut self, chunk: &[u8]) {
        if !self.initialized {
            self.valid = true;
            self.initialized = true;
        }
        if !self.valid || chunk.is_empty() {
            return;
        }
        if chunk.contains(&0) {
            self.valid = false;
            self.carry.clear();
            return;
        }
        let mut combined;
        let slice = if self.carry.is_empty() {
            chunk
        } else {
            combined = Vec::with_capacity(self.carry.len() + chunk.len());
            combined.extend_from_slice(&self.carry);
            combined.extend_from_slice(chunk);
            self.carry.clear();
            &combined
        };
        let mut offset = 0;
        while offset < slice.len() {
            match std::str::from_utf8(&slice[offset..]) {
                Ok(_) => break,
                Err(err) => {
                    offset += err.valid_up_to();
                    if err.error_len().is_none() {
                        // Incomplete multi-byte sequence at chunk end; carry into next chunk.
                        self.carry.extend_from_slice(&slice[offset..]);
                        break;
                    } else {
                        self.valid = false;
                        self.carry.clear();
                        break;
                    }
                }
            }
        }
    }

    fn finish(self) -> bool {
        if !self.initialized {
            return true;
        }
        self.valid && self.carry.is_empty()
    }
}

pub fn compute_root_sha256(entries: &[ManifestEntry]) -> String {
    let mut sorted: Vec<&ManifestEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut hasher = Sha256::new();
    for e in sorted {
        hasher.update(e.path.as_bytes());
        hasher.update([0u8]);
        hasher.update(e.size_bytes.to_string().as_bytes());
        hasher.update([0u8]);
        hasher.update(e.sha256.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

pub fn validate_sha256(hex: &str) -> Result<()> {
    ensure!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "无效 SHA-256 校验值：{hex}"
    );
    Ok(())
}

pub fn validate_store_id(id: &str, label: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "无效的 {label}：{id}"
    );
    Ok(())
}

pub fn normalize_rel_path(rel: &Path) -> Result<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| anyhow!("路径包含非 UTF-8 字符"))?;
                ensure!(
                    !s.is_empty() && !s.contains('\0') && !s.contains('\\') && !s.contains('/'),
                    "非法路径片段：{s}"
                );
                parts.push(s);
            }
            _ => bail!("目录快照仅允许相对普通路径：{}", rel.display()),
        }
    }
    ensure!(!parts.is_empty(), "相对路径不能为空");
    let joined = parts.join("/");
    ensure!(joined.len() <= 512, "相对路径过长（>512）：{joined}");
    Ok(joined)
}

pub fn validate_rel_path_str(raw: &str) -> Result<String> {
    ensure!(
        !raw.is_empty() && !raw.contains('\\') && !raw.contains('\0'),
        "相对路径格式非法：{raw}"
    );
    normalize_rel_path(Path::new(raw))
}

pub fn safe_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let mut out = root.to_path_buf();
    let mut count = 0usize;
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(seg) => {
                out.push(seg);
                count += 1;
            }
            _ => return None,
        }
    }
    (count > 0).then_some(out)
}

pub fn guess_media_type(path: &str, is_utf8: bool) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("glb") => "model/gltf-binary",
        Some("gltf") => "model/gltf+json",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("wav") => "audio/wav",
        Some("ogg") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("json") => "application/json",
        Some(
            "gd" | "tscn" | "tres" | "godot" | "cfg" | "import" | "md" | "txt" | "py" | "rs"
            | "toml" | "yaml" | "yml" | "shader" | "gdshader",
        ) => "text/plain",
        Some("pck" | "exe" | "dll" | "so" | "bin") => "application/octet-stream",
        _ => {
            if is_utf8 {
                "text/plain"
            } else {
                "application/octet-stream"
            }
        }
    }
}

fn verify_file_digest(path: &Path, expected_size: u64, expected_sha256: &str) -> Result<()> {
    let mut file =
        File::open(path).with_context(|| format!("打开待校验文件失败：{}", path.display()))?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    ensure!(
        total == expected_size,
        "字节大小不一致：期望 {expected_size}，实际 {total}"
    );
    let actual = format!("{:x}", hasher.finalize());
    ensure!(
        actual == expected_sha256,
        "SHA-256 校验不一致：期望 {expected_sha256}，实际 {actual}"
    );
    Ok(())
}

fn copy_and_verify_file(
    src: &Path,
    dst: &Path,
    expected_size: u64,
    expected_sha256: &str,
) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut reader =
        File::open(src).with_context(|| format!("读取制品 blob 失败：{}", src.display()))?;
    let tmp = dst.with_extension(format!("restore.{}", uuid::Uuid::new_v4().simple()));
    let mut writer =
        File::create(&tmp).with_context(|| format!("创建还原临时文件失败：{}", tmp.display()))?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut hasher = Sha256::new();
    let mut total = 0u64;

    let res: Result<()> = (|| {
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            writer.write_all(&buf[..n])?;
            total = total.saturating_add(n as u64);
        }
        writer.flush()?;
        Ok(())
    })();
    drop(writer);
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    let actual = format!("{:x}", hasher.finalize());
    if total != expected_size || actual != expected_sha256 {
        let _ = fs::remove_file(&tmp);
        bail!(
            "还原校验失败：期望 ({expected_size} bytes, {expected_sha256})，实际 ({total} bytes, {actual})"
        );
    }
    if let Err(err) = fs::rename(&tmp, dst) {
        if dst.exists() {
            let _ = fs::remove_file(dst);
            fs::rename(&tmp, dst).with_context(|| {
                format!("替换还原目标失败：{}（原始错误：{err}）", dst.display())
            })?;
        } else {
            let _ = fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("写入还原目标失败：{}", dst.display()));
        }
    }
    Ok(())
}

fn write_json_atomic<T: Serialize>(target: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let tmp = target.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, &bytes).with_context(|| format!("写入临时 JSON 失败：{}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, target) {
        if target.exists() {
            let _ = fs::remove_file(target);
            fs::rename(&tmp, target).with_context(|| {
                format!("原子替换 {} 失败（原始错误：{err}）", target.display())
            })?;
        } else {
            let _ = fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("替换 {} 失败", target.display()));
        }
    }
    Ok(())
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn minimal_valid_png_bytes() -> Vec<u8> {
        let img = image::RgbaImage::from_fn(8, 8, |x, y| {
            image::Rgba([(x * 32) as u8, (y * 32) as u8, 200, 255])
        });
        let mut cursor = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn synthetic_glb_bytes(size: usize) -> Vec<u8> {
        // Minimal GLB 2.0 header ("glTF", version 2, total length) + deterministic binary payload.
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&(size as u32).to_le_bytes());
        while out.len() < size {
            let i = out.len();
            out.push(((i * 31 + 17) & 0xFF) as u8);
        }
        out
    }

    fn synthetic_ttf_bytes(size: usize) -> Vec<u8> {
        // TrueType sfnt version 0x00010000 + deterministic binary payload.
        let mut out = Vec::with_capacity(size);
        out.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
        while out.len() < size {
            let i = out.len();
            out.push(((i * 13 + 7) & 0xFF) as u8);
        }
        out
    }

    #[test]
    fn roundtrip_large_project_over_128_files_4mib_single_and_16mib_total_with_binaries() {
        let root = temp_dir("ai-company-p04-roundtrip");
        let src = root.join("src_project");
        let dst = root.join("restored_project");
        let store = ArtifactStore::new(root.join("artifacts")).unwrap();

        // Create >128 files (140 scripts/scenes + binaries), including:
        // - Single binary > 4 MiB (5.5 MiB GLB mesh)
        // - Multiple large binary assets pushing total > 16 MiB (e.g., ~18.5 MiB total)
        // - Real valid PNG image, TTF font, Godot .import sidecars, and UTF-8 scripts.
        fs::create_dir_all(src.join("scripts")).unwrap();
        fs::create_dir_all(src.join("assets/textures")).unwrap();
        fs::create_dir_all(src.join("assets/models")).unwrap();
        fs::create_dir_all(src.join("assets/fonts")).unwrap();
        fs::create_dir_all(src.join(".godot")).unwrap();
        fs::write(src.join(".godot/should_ignore.cache"), b"rebuildable").unwrap();

        fs::write(
            src.join("project.godot"),
            "config_version=5\n[application]\nconfig/name=\"P04Test\"\n",
        )
        .unwrap();

        for i in 0..140 {
            let content =
                format!("extends Node\n# 模块 {i} — 中文 UTF-8 跨块验证\nconst ID := {i}\n");
            fs::write(src.join(format!("scripts/mod_{i:03}.gd")), content).unwrap();
        }

        let png = minimal_valid_png_bytes();
        fs::write(src.join("assets/textures/hero.png"), &png).unwrap();
        fs::write(
            src.join("assets/textures/hero.png.import"),
            "[remap]\nimporter=\"texture\"\n",
        )
        .unwrap();

        // Single file > 4 MiB (5.5 MiB GLB)
        let big_glb = synthetic_glb_bytes(5 * 1024 * 1024 + 512 * 1024);
        fs::write(src.join("assets/models/boss.glb"), &big_glb).unwrap();

        // Additional binaries so total project size > 16 MiB (~18.5 MiB total)
        let big_font = synthetic_ttf_bytes(6 * 1024 * 1024);
        fs::write(src.join("assets/fonts/NotoSansSC-Regular.ttf"), &big_font).unwrap();
        let level_pack = synthetic_glb_bytes(6 * 1024 * 1024 + 256 * 1024);
        fs::write(src.join("assets/models/level01.glb"), &level_pack).unwrap();

        let opts = CaptureOptions::default();
        let manifest = store.capture_directory(&src, &opts).unwrap();

        // Verify ALL acceptance thresholds: >128 files, >4 MiB single file, >16 MiB total!
        assert!(
            manifest.file_count > 128,
            "expected >128 files, got {}",
            manifest.file_count
        );
        assert_eq!(manifest.file_count, 146); // 140 scripts + project.godot + png + .import + 3 big binaries
        assert!(
            manifest.total_bytes > 16 * 1024 * 1024,
            "expected >16 MiB total, got {}",
            manifest.total_bytes
        );
        assert!(manifest
            .entries
            .iter()
            .any(|e| e.path == "assets/models/boss.glb" && e.size_bytes > 4 * 1024 * 1024));
        assert_eq!(manifest.binary_file_count, 4); // png + boss.glb + ttf + level01.glb
        assert!(manifest.skipped_ignored.iter().any(|s| s == ".godot/"));

        // Verify every blob in store
        let verified = store.verify_manifest(&manifest.manifest_id).unwrap();
        assert!(verified.ok);
        assert_eq!(verified.verified_files, manifest.file_count);
        assert_eq!(verified.verified_bytes, manifest.total_bytes);

        // Materialize to fresh destination and verify byte-for-byte identity
        let restored = store
            .materialize_manifest(&manifest.manifest_id, &dst)
            .unwrap();
        assert_eq!(restored.written_files, manifest.file_count);
        assert_eq!(restored.written_bytes, manifest.total_bytes);
        assert_eq!(restored.binary_files, 4);

        let dir_check = store
            .verify_directory_matches_manifest(&dst, &manifest.manifest_id, &opts)
            .unwrap();
        assert!(dir_check.ok);

        // Re-import / decode restored PNG and verify exact binary equality for GLB/TTF
        let restored_png = fs::read(dst.join("assets/textures/hero.png")).unwrap();
        assert_eq!(restored_png, png);
        let decoded = image::load_from_memory(&restored_png).unwrap();
        assert_eq!(decoded.width(), 8);
        assert_eq!(decoded.height(), 8);
        assert_eq!(
            fs::read(dst.join("assets/models/boss.glb")).unwrap(),
            big_glb
        );
        assert_eq!(
            fs::read(dst.join("assets/fonts/NotoSansSC-Regular.ttf")).unwrap(),
            big_font
        );
        assert!(dst.join("assets/textures/hero.png.import").is_file());
        assert!(!dst.join(".godot").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_blob_fails_verification_and_quota_never_silently_drops() {
        let root = temp_dir("ai-company-p04-failclosed");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.bin"), vec![42u8; 4096]).unwrap();
        fs::write(src.join("b.bin"), vec![99u8; 4096]).unwrap();

        let store = ArtifactStore::new(root.join("artifacts")).unwrap();
        // Quota too small -> MUST error, never silently drop b.bin!
        let small_quota = CaptureOptions {
            max_total_bytes: Some(5000),
            ..CaptureOptions::default()
        };
        assert!(store.capture_directory(&src, &small_quota).is_err());

        // Capture without cap, then corrupt one blob -> verify & materialize MUST fail!
        let mf = store
            .capture_directory(&src, &CaptureOptions::default())
            .unwrap();
        let entry = &mf.entries[0];
        let blob = store.blob_path(&entry.sha256).unwrap();
        fs::write(&blob, vec![0u8; entry.size_bytes as usize]).unwrap();
        assert!(store.verify_manifest(&mf.manifest_id).is_err());
        assert!(store
            .materialize_manifest(&mf.manifest_id, &root.join("out"))
            .is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_artifact_capture_verify_and_streaming_utf8_boundary() {
        let root = temp_dir("ai-company-p04-single");
        let src = root.join("ws");
        fs::create_dir_all(src.join("docs")).unwrap();
        // Put a 3-byte Chinese char straddling the 64 KiB chunk boundary.
        let mut boundary_text = "a".repeat(CHUNK_SIZE - 1);
        boundary_text.push_str("中文跨块测试");
        fs::write(src.join("docs/spec.md"), &boundary_text).unwrap();

        let store = ArtifactStore::new(root.join("artifacts")).unwrap();
        let art = store.capture_file(&src, "docs/spec.md").unwrap();
        assert_eq!(art.ref_type, "artifact");
        assert_eq!(art.path, "docs/spec.md");
        store.verify_artifact_ref(&art).unwrap();
        let stored = store.load_artifact(&art.artifact_id).unwrap();
        assert!(stored.is_utf8);

        let restored = store
            .materialize_artifact_in_dir(&art, &root.join("restored"))
            .unwrap();
        assert_eq!(fs::read_to_string(restored).unwrap(), boundary_text);
        let _ = fs::remove_dir_all(&root);
    }
}
