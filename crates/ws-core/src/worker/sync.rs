use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::errors::{Result, WSError};
use crate::worker::protocol::{
    compress_bytes, compress_files, decompress_bytes, decompress_files, read_frame, write_frame,
    AgentRequest, AgentResponse, FilePayload, ManifestEntry, LARGE_FILE_CHUNK_BYTES,
    PROTOCOL_VERSION, TARGET_BATCH_BYTES,
};

#[derive(Debug, Clone, Default)]
pub struct SyncStats {
    pub uploaded_files: usize,
    pub uploaded_bytes_raw: u64,
    pub uploaded_bytes_compressed: u64,
    pub deleted_files: usize,
    pub unchanged_files: usize,
}

impl SyncStats {
    pub fn merge(&mut self, other: SyncStats) {
        self.uploaded_files += other.uploaded_files;
        self.uploaded_bytes_raw += other.uploaded_bytes_raw;
        self.uploaded_bytes_compressed += other.uploaded_bytes_compressed;
        self.deleted_files += other.deleted_files;
        self.unchanged_files += other.unchanged_files;
    }
}

/// Resolve a relative path strictly inside `base`, rejecting absolute paths or `..`.
pub fn resolve_safe_path(base: &Path, rel: &str) -> Result<PathBuf> {
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return Err(WSError::Worker(format!(
            "Refusing absolute path in worker protocol: '{}'",
            rel
        )));
    }
    let mut clean = PathBuf::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(p) => clean.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(WSError::Worker(format!(
                    "Refusing path traversal in worker protocol: '{}'",
                    rel
                )));
            }
        }
    }
    Ok(if clean.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(clean)
    })
}

pub fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let trimmed = pat.trim();
        if trimmed.is_empty() {
            continue;
        }
        let glob = Glob::new(trimmed).map_err(|e| {
            WSError::Config(format!("Invalid sync glob pattern '{}': {}", trimmed, e))
        })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| WSError::Config(format!("Failed to compile sync globs: {}", e)))
}

pub fn scan_directory(
    root: &Path,
    excludes: &[String],
    includes: &[String],
    respect_gitignore: bool,
) -> Result<Vec<ManifestEntry>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let exclude_set = build_globset(excludes)?;
    let include_set = build_globset(includes)?;

    let mut entries_map: HashMap<String, ManifestEntry> = HashMap::new();

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .parents(false)
        .ignore(false)
        .require_git(false)
        .git_global(false)
        .git_ignore(respect_gitignore)
        .git_exclude(respect_gitignore)
        .follow_links(false);

    let skip_dot_git = respect_gitignore;
    builder.filter_entry(move |entry| {
        if skip_dot_git && entry.file_name() == ".git" {
            return false;
        }
        true
    });

    for dent in builder.build().flatten() {
        let path = dent.path();
        if path == root {
            continue;
        }
        let rel = match path.strip_prefix(root) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if exclude_set.is_match(&rel_str) && !include_set.is_match(&rel_str) {
            continue;
        }
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.is_dir() {
            continue;
        }
        if let Ok(entry) = build_manifest_entry(path, rel_str, &meta) {
            entries_map.insert(entry.rel_path.clone(), entry);
        }
    }

    // Force-include explicit include patterns even if gitignored
    if !includes.is_empty() {
        let mut inc_builder = WalkBuilder::new(root);
        inc_builder
            .hidden(false)
            .parents(false)
            .ignore(false)
            .git_global(false)
            .git_ignore(false)
            .git_exclude(false)
            .follow_links(false);
        inc_builder.filter_entry(|e| e.file_name() != ".git");

        for dent in inc_builder.build().flatten() {
            let path = dent.path();
            if path == root {
                continue;
            }
            let rel = match path.strip_prefix(root) {
                Ok(r) => r,
                Err(_) => continue,
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if entries_map.contains_key(&rel_str) || !include_set.is_match(&rel_str) {
                continue;
            }
            let meta = match fs::symlink_metadata(path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                continue;
            }
            if let Ok(entry) = build_manifest_entry(path, rel_str, &meta) {
                entries_map.insert(entry.rel_path.clone(), entry);
            }
        }
    }

    let mut entries: Vec<ManifestEntry> = entries_map.into_values().collect();
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(entries)
}

pub fn build_manifest_entry(
    path: &Path,
    rel_path: String,
    meta: &fs::Metadata,
) -> Result<ManifestEntry> {
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    };
    #[cfg(not(unix))]
    let mode = 0o644;

    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)?.to_string_lossy().to_string();
        let hash = *blake3::hash(target.as_bytes()).as_bytes();
        return Ok(ManifestEntry {
            rel_path,
            size: target.len() as u64,
            mtime_secs,
            mode,
            blake3: hash,
            is_symlink: true,
            symlink_target: Some(target),
        });
    }

    let mut hasher = blake3::Hasher::new();
    let mut file = fs::File::open(path)?;
    std::io::copy(&mut file, &mut hasher)?;
    let hash = *hasher.finalize().as_bytes();

    Ok(ManifestEntry {
        rel_path,
        size: meta.len(),
        mtime_secs,
        mode,
        blake3: hash,
        is_symlink: false,
        symlink_target: None,
    })
}

pub fn diff_manifests<'a>(
    local: &'a [ManifestEntry],
    remote: &[ManifestEntry],
) -> (Vec<&'a ManifestEntry>, Vec<String>, usize) {
    let remote_map: HashMap<&str, &ManifestEntry> =
        remote.iter().map(|e| (e.rel_path.as_str(), e)).collect();
    let local_set: HashSet<&str> = local.iter().map(|e| e.rel_path.as_str()).collect();

    let mut to_upload = Vec::new();
    let mut unchanged = 0usize;

    for entry in local {
        match remote_map.get(entry.rel_path.as_str()) {
            Some(rem)
                if rem.is_symlink == entry.is_symlink
                    && rem.symlink_target == entry.symlink_target
                    && rem.size == entry.size
                    && rem.blake3 == entry.blake3
                    && rem.mode == entry.mode =>
            {
                unchanged += 1;
            }
            _ => to_upload.push(entry),
        }
    }

    let mut to_delete: Vec<String> = remote
        .iter()
        .filter(|e| !local_set.contains(e.rel_path.as_str()))
        .map(|e| e.rel_path.clone())
        .collect();
    to_delete.sort();

    (to_upload, to_delete, unchanged)
}

pub fn read_file_payload(root: &Path, entry: &ManifestEntry) -> Result<FilePayload> {
    let full = root.join(&entry.rel_path);
    if entry.is_symlink {
        Ok(FilePayload {
            rel_path: entry.rel_path.clone(),
            mode: entry.mode,
            mtime_secs: entry.mtime_secs,
            is_symlink: true,
            symlink_target: entry.symlink_target.clone(),
            content: Vec::new(),
        })
    } else {
        let content = fs::read(&full)?;
        Ok(FilePayload {
            rel_path: entry.rel_path.clone(),
            mode: entry.mode,
            mtime_secs: entry.mtime_secs,
            is_symlink: false,
            symlink_target: None,
            content,
        })
    }
}

pub fn apply_file_payload(base_dir: &Path, payload: &FilePayload) -> Result<u64> {
    let dest = resolve_safe_path(base_dir, &payload.rel_path)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }

    if payload.is_symlink {
        if dest.exists() || fs::symlink_metadata(&dest).is_ok() {
            let _ = fs::remove_file(&dest).or_else(|_| fs::remove_dir_all(&dest));
        }
        #[cfg(unix)]
        if let Some(ref target) = payload.symlink_target {
            std::os::unix::fs::symlink(target, &dest)?;
        }
        return Ok(0);
    }

    let tmp_name = format!(
        ".ws-tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let tmp_path = dest
        .parent()
        .unwrap_or(base_dir)
        .join(tmp_name);
    fs::write(&tmp_path, &payload.content)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(payload.mode));
    }

    if payload.mtime_secs > 0 {
        if let Ok(file) = fs::OpenOptions::new().write(true).open(&tmp_path) {
            let ts = UNIX_EPOCH + Duration::from_secs(payload.mtime_secs as u64);
            let _ = file.set_modified(ts);
        }
    }

    if dest.is_dir() {
        fs::remove_dir_all(&dest)?;
    }
    fs::rename(&tmp_path, &dest)?;

    Ok(payload.content.len() as u64)
}

/// High-level client speaking the framed protocol to `ws _worker-agent`.
pub struct AgentConnection<S> {
    stream: S,
}

impl<S> AgentConnection<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub fn new(stream: S) -> Self {
        Self { stream }
    }

    pub async fn request(&mut self, req: &AgentRequest) -> Result<AgentResponse> {
        write_frame(&mut self.stream, req).await?;
        let resp: Option<AgentResponse> = read_frame(&mut self.stream).await?;
        match resp {
            Some(AgentResponse::Error { message }) => Err(WSError::Worker(message)),
            Some(other) => Ok(other),
            None => Err(WSError::Worker(
                "Worker agent closed connection unexpectedly (is 'ws' installed on the worker?)"
                    .to_string(),
            )),
        }
    }

    pub async fn hello(&mut self) -> Result<String> {
        let resp = self
            .request(&AgentRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
                ws_version: env!("CARGO_PKG_VERSION").to_string(),
            })
            .await?;
        match resp {
            AgentResponse::HelloAck {
                ok: true,
                ws_version,
                ..
            } => Ok(ws_version),
            AgentResponse::HelloAck {
                ok: false, message, ..
            } => Err(WSError::Worker(message.unwrap_or_else(|| {
                "Worker protocol version mismatch".to_string()
            }))),
            other => Err(WSError::Worker(format!(
                "Unexpected Hello response: {:?}",
                other
            ))),
        }
    }

    pub async fn system_status(&mut self) -> Result<AgentResponse> {
        self.request(&AgentRequest::SystemStatus).await
    }

    pub async fn ensure_project(
        &mut self,
        project_name: &str,
        remote_root: &str,
    ) -> Result<(String, bool)> {
        let resp = self
            .request(&AgentRequest::EnsureProject {
                project_name: project_name.to_string(),
                remote_root: remote_root.to_string(),
            })
            .await?;
        match resp {
            AgentResponse::ProjectReady {
                remote_project_dir,
                already_existed,
            } => Ok((remote_project_dir, already_existed)),
            other => Err(WSError::Worker(format!(
                "Unexpected EnsureProject response: {:?}",
                other
            ))),
        }
    }

    pub async fn push_single_file(
        &mut self,
        root_rel: &str,
        rel_path: &str,
        content: Vec<u8>,
        mode: u32,
    ) -> Result<()> {
        let payload = FilePayload {
            rel_path: rel_path.to_string(),
            mode,
            mtime_secs: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            is_symlink: false,
            symlink_target: None,
            content,
        };
        let zstd_payload = compress_files(&[payload])?;
        self.request(&AgentRequest::PushBatch {
            root_rel: root_rel.to_string(),
            zstd_payload,
        })
        .await?;
        Ok(())
    }

    pub async fn sync_directory(
        &mut self,
        local_dir: &Path,
        remote_root_rel: &str,
        excludes: &[String],
        includes: &[String],
        respect_gitignore: bool,
        delete_remote: bool,
    ) -> Result<SyncStats> {
        self.sync_directory_with_progress(
            local_dir,
            remote_root_rel,
            excludes,
            includes,
            respect_gitignore,
            delete_remote,
            None,
        )
        .await
    }

    pub async fn sync_directory_with_progress(
        &mut self,
        local_dir: &Path,
        remote_root_rel: &str,
        excludes: &[String],
        includes: &[String],
        respect_gitignore: bool,
        delete_remote: bool,
        progress_label: Option<&str>,
    ) -> Result<SyncStats> {
        let local_manifest = scan_directory(local_dir, excludes, includes, respect_gitignore)?;
        let remote_resp = self
            .request(&AgentRequest::ScanManifest {
                root_rel: remote_root_rel.to_string(),
                excludes: excludes.to_vec(),
                includes: includes.to_vec(),
                respect_gitignore,
            })
            .await?;
        let remote_manifest = match remote_resp {
            AgentResponse::Manifest { entries } => entries,
            other => {
                return Err(WSError::Worker(format!(
                    "Unexpected ScanManifest response: {:?}",
                    other
                )))
            }
        };

        let (to_upload, mut to_delete, unchanged) = diff_manifests(&local_manifest, &remote_manifest);
        if respect_gitignore && !to_delete.is_empty() {
            let mut gi_builder = ignore::gitignore::GitignoreBuilder::new(local_dir);
            let gi_path = local_dir.join(".gitignore");
            if gi_path.is_file() {
                let _ = gi_builder.add(&gi_path);
            }
            if let Ok(gi) = gi_builder.build() {
                to_delete.retain(|rel| !gi.matched_path_or_any_parents(local_dir.join(rel), false).is_ignore());
            }
        }
        let mut stats = SyncStats {
            unchanged_files: unchanged,
            ..Default::default()
        };

        let total_upload_files = to_upload.len();
        let total_upload_bytes: u64 = to_upload.iter().map(|e| e.size).sum();
        let show_progress = progress_label.is_some() && total_upload_files > 0;
        let label = progress_label.unwrap_or("");

        if show_progress {
            render_progress(label, 0, total_upload_files, 0, total_upload_bytes);
        }

        // Stream uploads in compressed batches (or chunked for large files)
        let mut batch: Vec<FilePayload> = Vec::new();
        let mut batch_bytes: usize = 0;

        for entry in to_upload {
            if !entry.is_symlink && entry.size > LARGE_FILE_CHUNK_BYTES as u64 {
                if !batch.is_empty() {
                    self.flush_push_batch(remote_root_rel, &batch, &mut stats)
                        .await?;
                    batch.clear();
                    batch_bytes = 0;
                    if show_progress {
                        render_progress(
                            label,
                            stats.uploaded_files,
                            total_upload_files,
                            stats.uploaded_bytes_raw,
                            total_upload_bytes,
                        );
                    }
                }
                self.push_large_file_chunked(
                    local_dir,
                    remote_root_rel,
                    entry,
                    &mut stats,
                    if show_progress {
                        Some((label, total_upload_files, total_upload_bytes))
                    } else {
                        None
                    },
                )
                .await?;
                continue;
            }
            let payload = read_file_payload(local_dir, entry)?;
            let raw_len = payload.content.len();
            if !batch.is_empty() && batch_bytes + raw_len > TARGET_BATCH_BYTES {
                self.flush_push_batch(remote_root_rel, &batch, &mut stats)
                    .await?;
                batch.clear();
                batch_bytes = 0;
                if show_progress {
                    render_progress(
                        label,
                        stats.uploaded_files,
                        total_upload_files,
                        stats.uploaded_bytes_raw,
                        total_upload_bytes,
                    );
                }
            }
            batch_bytes += raw_len;
            batch.push(payload);
        }
        if !batch.is_empty() {
            self.flush_push_batch(remote_root_rel, &batch, &mut stats)
                .await?;
        }
        if show_progress {
            clear_progress();
        }

        if delete_remote && !to_delete.is_empty() {
            stats.deleted_files = to_delete.len();
            self.request(&AgentRequest::DeletePaths {
                root_rel: remote_root_rel.to_string(),
                paths: to_delete,
            })
            .await?;
        }

        Ok(stats)
    }

    async fn push_large_file_chunked(
        &mut self,
        local_dir: &Path,
        remote_root_rel: &str,
        entry: &ManifestEntry,
        stats: &mut SyncStats,
        progress: Option<(&str, usize, u64)>,
    ) -> Result<()> {
        use std::io::Read;
        let full = local_dir.join(&entry.rel_path);
        let mut file = fs::File::open(&full)?;
        let mut buf = vec![0u8; LARGE_FILE_CHUNK_BYTES];
        let mut offset: u64 = 0;
        let total_size = entry.size;

        loop {
            let n = file.read(&mut buf)?;
            let is_last = n == 0 || offset + (n as u64) >= total_size;
            let zstd_chunk = compress_bytes(&buf[..n])?;
            let comp_len = zstd_chunk.len() as u64;
            self.request(&AgentRequest::PushChunk {
                root_rel: remote_root_rel.to_string(),
                rel_path: entry.rel_path.clone(),
                offset,
                total_size,
                mode: entry.mode,
                mtime_secs: entry.mtime_secs,
                zstd_chunk,
                is_last,
            })
            .await?;
            stats.uploaded_bytes_raw += n as u64;
            stats.uploaded_bytes_compressed += comp_len;
            offset += n as u64;
            if let Some((label, total_files, total_bytes)) = progress {
                render_progress(
                    label,
                    stats.uploaded_files + usize::from(is_last),
                    total_files,
                    stats.uploaded_bytes_raw,
                    total_bytes,
                );
            }
            if is_last {
                break;
            }
        }

        stats.uploaded_files += 1;
        Ok(())
    }

    async fn flush_push_batch(
        &mut self,
        remote_root_rel: &str,
        batch: &[FilePayload],
        stats: &mut SyncStats,
    ) -> Result<()> {
        let raw_bytes: u64 = batch.iter().map(|f| f.content.len() as u64).sum();
        let zstd_payload = compress_files(batch)?;
        let comp_bytes = zstd_payload.len() as u64;
        self.request(&AgentRequest::PushBatch {
            root_rel: remote_root_rel.to_string(),
            zstd_payload,
        })
        .await?;
        stats.uploaded_files += batch.len();
        stats.uploaded_bytes_raw += raw_bytes;
        stats.uploaded_bytes_compressed += comp_bytes;
        Ok(())
    }

    pub async fn pull_paths(
        &mut self,
        remote_root_rel: &str,
        local_dest_dir: &Path,
        paths: &[String],
    ) -> Result<(usize, u64, Vec<String>)> {
        self.pull_paths_with_progress(remote_root_rel, local_dest_dir, paths, None)
            .await
    }

    pub async fn pull_paths_with_progress(
        &mut self,
        remote_root_rel: &str,
        local_dest_dir: &Path,
        paths: &[String],
        progress_label: Option<&str>,
    ) -> Result<(usize, u64, Vec<String>)> {
        let manifest_resp = self
            .request(&AgentRequest::PullManifest {
                root_rel: remote_root_rel.to_string(),
                paths: paths.to_vec(),
            })
            .await?;
        let (entries, missing) = match manifest_resp {
            AgentResponse::PullManifest { entries, missing } => (entries, missing),
            other => {
                return Err(WSError::Worker(format!(
                    "Unexpected PullManifest response: {:?}",
                    other
                )))
            }
        };

        // Filter out files that already exist locally with identical size & blake3 hash
        let mut to_pull: Vec<ManifestEntry> = Vec::with_capacity(entries.len());
        for entry in entries {
            let dest = resolve_safe_path(local_dest_dir, &entry.rel_path)?;
            if let Ok(local_meta) = fs::symlink_metadata(&dest) {
                if !local_meta.is_dir() {
                    if let Ok(local_entry) =
                        build_manifest_entry(&dest, entry.rel_path.clone(), &local_meta)
                    {
                        if local_entry.is_symlink == entry.is_symlink
                            && local_entry.symlink_target == entry.symlink_target
                            && local_entry.size == entry.size
                            && local_entry.blake3 == entry.blake3
                        {
                            continue;
                        }
                    }
                }
            }
            to_pull.push(entry);
        }

        let total_files = to_pull.len();
        let total_bytes: u64 = to_pull.iter().map(|e| e.size).sum();
        let show_progress = progress_label.is_some() && total_files > 0;
        let label = progress_label.unwrap_or("");

        if show_progress {
            render_pull_progress(label, 0, total_files, 0, total_bytes);
        }

        let mut done_files = 0usize;
        let mut pulled_bytes = 0u64;

        for entry in &to_pull {
            if entry.is_symlink {
                let resp = self
                    .request(&AgentRequest::PullPaths {
                        root_rel: remote_root_rel.to_string(),
                        paths: vec![entry.rel_path.clone()],
                    })
                    .await?;
                if let AgentResponse::PullBatch { zstd_payload, .. } = resp {
                    for file in decompress_files(&zstd_payload)? {
                        pulled_bytes += apply_file_payload(local_dest_dir, &file)?;
                    }
                }
                done_files += 1;
                if show_progress {
                    render_pull_progress(label, done_files, total_files, pulled_bytes, total_bytes);
                }
                continue;
            }

            let dest = resolve_safe_path(local_dest_dir, &entry.rel_path)?;
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            let staging_name = format!(
                ".ws-pull-{:x}",
                blake3::hash(entry.rel_path.as_bytes()).as_bytes()[0..8]
                    .iter()
                    .fold(0u64, |acc, &b| (acc << 8) | b as u64)
            );
            let staging_path = dest.parent().unwrap_or(local_dest_dir).join(staging_name);
            let mut out_file = fs::File::create(&staging_path)?;

            let mut offset = 0u64;
            loop {
                let chunk_resp = self
                    .request(&AgentRequest::PullChunk {
                        root_rel: remote_root_rel.to_string(),
                        rel_path: entry.rel_path.clone(),
                        offset,
                        max_bytes: LARGE_FILE_CHUNK_BYTES,
                    })
                    .await?;
                let (zstd_chunk, raw_len, is_last) = match chunk_resp {
                    AgentResponse::PullChunk {
                        zstd_chunk,
                        raw_len,
                        is_last,
                    } => (zstd_chunk, raw_len, is_last),
                    other => {
                        let _ = fs::remove_file(&staging_path);
                        return Err(WSError::Worker(format!(
                            "Unexpected PullChunk response: {:?}",
                            other
                        )));
                    }
                };
                if raw_len > 0 {
                    let raw = decompress_bytes(&zstd_chunk)?;
                    out_file.write_all(&raw)?;
                    offset += raw.len() as u64;
                    pulled_bytes += raw.len() as u64;
                    if show_progress {
                        render_pull_progress(
                            label,
                            done_files,
                            total_files,
                            pulled_bytes,
                            total_bytes,
                        );
                    }
                }
                if is_last {
                    break;
                }
            }
            drop(out_file);

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = entry.mode & 0o7777;
                if mode != 0 {
                    let _ = fs::set_permissions(&staging_path, fs::Permissions::from_mode(mode));
                }
            }
            if entry.mtime_secs > 0 {
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&staging_path) {
                    let ts = UNIX_EPOCH + Duration::from_secs(entry.mtime_secs as u64);
                    let _ = f.set_modified(ts);
                }
            }
            if dest.is_dir() {
                let _ = fs::remove_dir_all(&dest);
            }
            fs::rename(&staging_path, &dest)?;

            done_files += 1;
            if show_progress {
                render_pull_progress(label, done_files, total_files, pulled_bytes, total_bytes);
            }
        }

        if show_progress {
            clear_progress();
        }
        Ok((done_files, pulled_bytes, missing))
    }

    pub async fn push_incremental_paths(
        &mut self,
        local_dir: &Path,
        remote_root_rel: &str,
        changed_rel_paths: &[String],
        deleted_rel_paths: &[String],
    ) -> Result<SyncStats> {
        let mut stats = SyncStats::default();
        let mut batch = Vec::new();
        let mut batch_bytes = 0usize;

        for rel in changed_rel_paths {
            let full = local_dir.join(rel);
            let meta = match fs::symlink_metadata(&full) {
                Ok(m) if !m.is_dir() => m,
                _ => continue,
            };
            let entry = build_manifest_entry(&full, rel.clone(), &meta)?;
            if !entry.is_symlink && entry.size > LARGE_FILE_CHUNK_BYTES as u64 {
                if !batch.is_empty() {
                    self.flush_push_batch(remote_root_rel, &batch, &mut stats)
                        .await?;
                    batch.clear();
                    batch_bytes = 0;
                }
                self.push_large_file_chunked(local_dir, remote_root_rel, &entry, &mut stats, None)
                    .await?;
                continue;
            }
            let payload = read_file_payload(local_dir, &entry)?;
            let raw_len = payload.content.len();
            if !batch.is_empty() && batch_bytes + raw_len > TARGET_BATCH_BYTES {
                self.flush_push_batch(remote_root_rel, &batch, &mut stats)
                    .await?;
                batch.clear();
                batch_bytes = 0;
            }
            batch_bytes += raw_len;
            batch.push(payload);
        }

        if !batch.is_empty() {
            self.flush_push_batch(remote_root_rel, &batch, &mut stats)
                .await?;
        }

        if !deleted_rel_paths.is_empty() {
            stats.deleted_files = deleted_rel_paths.len();
            self.request(&AgentRequest::DeletePaths {
                root_rel: remote_root_rel.to_string(),
                paths: deleted_rel_paths.to_vec(),
            })
            .await?;
        }

        Ok(stats)
    }

    pub async fn shutdown(&mut self) {
        let _ = write_frame(&mut self.stream, &AgentRequest::Shutdown).await;
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", (bytes as f64) / 1024.0)
    } else {
        format!("{} B", bytes)
    }
}

fn render_progress(label: &str, done_files: usize, total_files: usize, sent_bytes: u64, total_bytes: u64) {
    render_transfer_progress("↑", label, done_files, total_files, sent_bytes, total_bytes);
}

fn render_pull_progress(label: &str, done_files: usize, total_files: usize, pulled_bytes: u64, total_bytes: u64) {
    render_transfer_progress("↓", label, done_files, total_files, pulled_bytes, total_bytes);
}

fn render_transfer_progress(
    arrow: &str,
    label: &str,
    done_files: usize,
    total_files: usize,
    done_bytes: u64,
    total_bytes: u64,
) {
    if !std::io::stderr().is_terminal() {
        return;
    }
    let pct = if total_bytes > 0 {
        ((done_bytes.min(total_bytes) as f64 / total_bytes as f64) * 100.0).round() as u32
    } else if total_files > 0 {
        ((done_files.min(total_files) as f64 / total_files as f64) * 100.0).round() as u32
    } else {
        100
    };
    let mut err = std::io::stderr().lock();
    let _ = write!(
        err,
        "\r\x1b[2K  {} {}: {}/{} files ({} / {}, {}%)",
        arrow,
        label,
        done_files.min(total_files),
        total_files,
        format_bytes(done_bytes.min(total_bytes)),
        format_bytes(total_bytes),
        pct
    );
    let _ = err.flush();
}

fn clear_progress() {
    if !std::io::stderr().is_terminal() {
        return;
    }
    let mut err = std::io::stderr().lock();
    let _ = write!(err, "\r\x1b[2K");
    let _ = err.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_resolve_safe_path_blocks_traversal() {
        let base = Path::new("/tmp/proj");
        assert_eq!(
            resolve_safe_path(base, "src/main.rs").unwrap(),
            PathBuf::from("/tmp/proj/src/main.rs")
        );
        assert!(resolve_safe_path(base, "../etc/passwd").is_err());
        assert!(resolve_safe_path(base, "/etc/passwd").is_err());
    }

    #[test]
    fn test_scan_respects_gitignore_and_preserves_cache() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n*.log\n.env\n").unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(root.join("target/debug/bin"), "binary").unwrap();
        fs::write(root.join("app.log"), "logs").unwrap();
        fs::write(root.join(".env"), "SECRET=1").unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn ok() {}").unwrap();

        let entries = scan_directory(root, &[], &[".env".to_string()], true).unwrap();
        let paths: Vec<&str> = entries.iter().map(|e| e.rel_path.as_str()).collect();
        assert!(paths.contains(&"src/lib.rs"));
        assert!(paths.contains(&".gitignore"));
        assert!(paths.contains(&".env")); // force-included
        assert!(!paths.iter().any(|p| p.starts_with("target/")));
        assert!(!paths.iter().any(|p| *p == ".git" || p.starts_with(".git/")));
        assert!(!paths.contains(&"app.log"));
    }
}
