use std::fs;
use std::path::{Path, PathBuf};

use tokio::io::{AsyncRead, AsyncWrite};
use walkdir::WalkDir;

use crate::errors::Result;
use crate::worker::config::{load_worker_host_config, worker_host_config_path, WorkerHostConfig};
use crate::worker::protocol::{
    compress_files, decompress_bytes, decompress_files, read_frame, write_frame, AgentRequest,
    AgentResponse, FilePayload, ManifestEntry, PROTOCOL_VERSION,
};
use crate::worker::ssh_config::expand_tilde;
use crate::worker::sync::{
    apply_file_payload, build_manifest_entry, read_file_payload, resolve_safe_path, scan_directory,
};

pub const WORKER_NOT_ENABLED_MSG: &str =
    "Worker mode is not enabled on this machine. Run 'ws worker enable' on the worker machine first.";

/// Run the remote worker agent loop over `stdin`/`stdout` (used by `ws _worker-agent`).
pub async fn run_stdio_agent() -> Result<()> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    let host_cfg_path = worker_host_config_path().ok();
    run_agent_with_host_config(stdin, stdout, host_cfg_path).await
}

/// Run the worker agent loop over any async reader/writer using the default host config path.
pub async fn run_agent<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let host_cfg_path = worker_host_config_path().ok();
    run_agent_with_host_config(reader, writer, host_cfg_path).await
}

/// Run the worker agent loop with an explicit `worker-host.yml` path (enables isolated E2E tests).
pub async fn run_agent_with_host_config<R, W>(
    mut reader: R,
    mut writer: W,
    host_config_path: Option<PathBuf>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut project_dir: Option<PathBuf> = None;

    while let Some(req) = read_frame::<_, AgentRequest>(&mut reader).await? {
        if matches!(req, AgentRequest::Shutdown) {
            break;
        }
        let host_cfg = load_effective_host_config(host_config_path.as_deref());
        let resp = handle_request(req, &mut project_dir, &host_cfg);
        write_frame(&mut writer, &resp).await?;
    }

    Ok(())
}

fn load_effective_host_config(path: Option<&Path>) -> WorkerHostConfig {
    match path {
        Some(p) => load_worker_host_config(p).unwrap_or_default(),
        None => WorkerHostConfig::default(),
    }
}

fn handle_request(
    req: AgentRequest,
    project_dir: &mut Option<PathBuf>,
    host_cfg: &WorkerHostConfig,
) -> AgentResponse {
    if !host_cfg.enabled {
        return match req {
            AgentRequest::Hello { .. } => AgentResponse::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                ws_version: env!("CARGO_PKG_VERSION").to_string(),
                ok: false,
                message: Some(WORKER_NOT_ENABLED_MSG.to_string()),
            },
            AgentRequest::Shutdown => AgentResponse::Ack { count: 0, bytes: 0 },
            _ => AgentResponse::Error {
                message: WORKER_NOT_ENABLED_MSG.to_string(),
            },
        };
    }

    match req {
        AgentRequest::Hello {
            protocol_version, ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                AgentResponse::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    ws_version: env!("CARGO_PKG_VERSION").to_string(),
                    ok: false,
                    message: Some(format!(
                        "Protocol version mismatch: local={}, worker={}. Update 'ws' on both machines.",
                        protocol_version, PROTOCOL_VERSION
                    )),
                }
            } else {
                AgentResponse::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    ws_version: env!("CARGO_PKG_VERSION").to_string(),
                    ok: true,
                    message: None,
                }
            }
        }
        AgentRequest::SystemStatus => collect_system_status(host_cfg),
        AgentRequest::EnsureProject {
            project_name,
            remote_root,
        } => {
            let requested_base = expand_tilde(&remote_root);
            let allowed_base = expand_tilde(&host_cfg.allowed_root);
            if !host_cfg.allowed_root.trim().is_empty() && !requested_base.starts_with(&allowed_base)
            {
                return AgentResponse::Error {
                    message: format!(
                        "Requested remote_root '{}' is outside this worker's allowed root '{}'.",
                        requested_base.display(),
                        allowed_base.display()
                    ),
                };
            }
            let target = match resolve_safe_path(&requested_base, &project_name) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let already_existed = target.join("ws-project.yml").is_file();
            if let Err(e) = fs::create_dir_all(&target) {
                return AgentResponse::Error {
                    message: format!("Failed to create remote project dir '{}': {}", target.display(), e),
                };
            }
            *project_dir = Some(target.clone());
            AgentResponse::ProjectReady {
                remote_project_dir: target.to_string_lossy().to_string(),
                already_existed,
            }
        }
        AgentRequest::ScanManifest {
            root_rel,
            excludes,
            includes,
            respect_gitignore,
        } => {
            let base = match project_dir.as_ref() {
                Some(d) => d,
                None => {
                    return AgentResponse::Error {
                        message: "EnsureProject must be called before ScanManifest".to_string(),
                    }
                }
            };
            let target = match resolve_safe_path(base, &root_rel) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            match scan_directory(&target, &excludes, &includes, respect_gitignore) {
                Ok(entries) => AgentResponse::Manifest { entries },
                Err(e) => AgentResponse::Error { message: e.to_string() },
            }
        }
        AgentRequest::PushBatch {
            root_rel,
            zstd_payload,
        } => {
            let base = match project_dir.as_ref() {
                Some(d) => d,
                None => {
                    return AgentResponse::Error {
                        message: "EnsureProject must be called before PushBatch".to_string(),
                    }
                }
            };
            let target = match resolve_safe_path(base, &root_rel) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let files = match decompress_files(&zstd_payload) {
                Ok(f) => f,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let mut total_bytes = 0u64;
            for file in &files {
                match apply_file_payload(&target, file) {
                    Ok(n) => total_bytes += n,
                    Err(e) => {
                        return AgentResponse::Error {
                            message: format!("Failed to write '{}': {}", file.rel_path, e),
                        }
                    }
                }
            }
            AgentResponse::Ack {
                count: files.len(),
                bytes: total_bytes,
            }
        }
        AgentRequest::DeletePaths { root_rel, paths } => {
            let base = match project_dir.as_ref() {
                Some(d) => d,
                None => {
                    return AgentResponse::Error {
                        message: "EnsureProject must be called before DeletePaths".to_string(),
                    }
                }
            };
            let target = match resolve_safe_path(base, &root_rel) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let mut count = 0usize;
            for rel in paths {
                let full = match resolve_safe_path(&target, &rel) {
                    Ok(p) => p,
                    Err(e) => return AgentResponse::Error { message: e.to_string() },
                };
                if fs::symlink_metadata(&full).is_ok() {
                    let _ = fs::remove_file(&full).or_else(|_| fs::remove_dir_all(&full));
                    count += 1;
                    prune_empty_parents(&full, &target);
                }
            }
            AgentResponse::Ack { count, bytes: 0 }
        }
        AgentRequest::PullPaths { root_rel, paths } => {
            let base = match project_dir.as_ref() {
                Some(d) => d,
                None => {
                    return AgentResponse::Error {
                        message: "EnsureProject must be called before PullPaths".to_string(),
                    }
                }
            };
            let target = match resolve_safe_path(base, &root_rel) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let mut payloads: Vec<FilePayload> = Vec::new();
            let mut missing: Vec<String> = Vec::new();

            for rel in paths {
                let full = match resolve_safe_path(&target, &rel) {
                    Ok(p) => p,
                    Err(e) => return AgentResponse::Error { message: e.to_string() },
                };
                let meta = match fs::symlink_metadata(&full) {
                    Ok(m) => m,
                    Err(_) => {
                        missing.push(rel);
                        continue;
                    }
                };
                if meta.is_dir() {
                    for dent in WalkDir::new(&full).into_iter().flatten() {
                        let p = dent.path();
                        let dm = match fs::symlink_metadata(p) {
                            Ok(m) if !m.is_dir() => m,
                            _ => continue,
                        };
                        if let Ok(r) = p.strip_prefix(&target) {
                            let r_str = r.to_string_lossy().replace('\\', "/");
                            if let Ok(entry) = build_manifest_entry(p, r_str, &dm) {
                                if let Ok(payload) = read_file_payload(&target, &entry) {
                                    payloads.push(payload);
                                }
                            }
                        }
                    }
                } else if let Ok(entry) = build_manifest_entry(&full, rel.clone(), &meta) {
                    if let Ok(payload) = read_file_payload(&target, &entry) {
                        payloads.push(payload);
                    }
                }
            }

            match compress_files(&payloads) {
                Ok(zstd_payload) => AgentResponse::PullBatch {
                    zstd_payload,
                    missing,
                },
                Err(e) => AgentResponse::Error { message: e.to_string() },
            }
        }
        AgentRequest::PushChunk {
            root_rel,
            rel_path,
            offset,
            total_size: _,
            mode,
            mtime_secs,
            zstd_chunk,
            is_last,
        } => {
            let base = match project_dir.as_ref() {
                Some(d) => d,
                None => {
                    return AgentResponse::Error {
                        message: "EnsureProject must be called before PushChunk".to_string(),
                    }
                }
            };
            let target = match resolve_safe_path(base, &root_rel) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let dest = match resolve_safe_path(&target, &rel_path) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let parent = dest.parent().unwrap_or(&target);
            if let Err(e) = fs::create_dir_all(parent) {
                return AgentResponse::Error {
                    message: format!("Failed to create directory '{}': {}", parent.display(), e),
                };
            }
            let chunk = match decompress_bytes(&zstd_chunk) {
                Ok(c) => c,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };

            let staging_name = format!(
                ".ws-chunk-{:x}",
                blake3::hash(rel_path.as_bytes()).as_bytes()[0..8]
                    .iter()
                    .fold(0u64, |acc, &b| (acc << 8) | b as u64)
            );
            let staging_path = parent.join(staging_name);

            let open_res = if offset == 0 {
                fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&staging_path)
            } else {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&staging_path)
            };
            let mut file = match open_res {
                Ok(f) => f,
                Err(e) => {
                    return AgentResponse::Error {
                        message: format!("Failed to open staging file for '{}': {}", rel_path, e),
                    }
                }
            };
            if let Err(e) = std::io::Write::write_all(&mut file, &chunk) {
                let _ = fs::remove_file(&staging_path);
                return AgentResponse::Error {
                    message: format!("Failed to write chunk for '{}': {}", rel_path, e),
                };
            }
            drop(file);

            if is_last {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&staging_path, fs::Permissions::from_mode(mode));
                }
                if mtime_secs > 0 {
                    if let Ok(f) = fs::OpenOptions::new().write(true).open(&staging_path) {
                        let ts = std::time::UNIX_EPOCH
                            + std::time::Duration::from_secs(mtime_secs as u64);
                        let _ = f.set_modified(ts);
                    }
                }
                if dest.is_dir() {
                    let _ = fs::remove_dir_all(&dest);
                }
                if let Err(e) = fs::rename(&staging_path, &dest) {
                    let _ = fs::remove_file(&staging_path);
                    return AgentResponse::Error {
                        message: format!("Failed to finalize '{}': {}", rel_path, e),
                    };
                }
            }

            AgentResponse::Ack {
                count: if is_last { 1 } else { 0 },
                bytes: chunk.len() as u64,
            }
        }
        AgentRequest::PullManifest { root_rel, paths } => {
            let base = match project_dir.as_ref() {
                Some(d) => d,
                None => {
                    return AgentResponse::Error {
                        message: "EnsureProject must be called before PullManifest".to_string(),
                    }
                }
            };
            let target = match resolve_safe_path(base, &root_rel) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let mut entries: Vec<ManifestEntry> = Vec::new();
            let mut missing: Vec<String> = Vec::new();

            for rel in paths {
                let full = match resolve_safe_path(&target, &rel) {
                    Ok(p) => p,
                    Err(e) => return AgentResponse::Error { message: e.to_string() },
                };
                let meta = match fs::symlink_metadata(&full) {
                    Ok(m) => m,
                    Err(_) => {
                        missing.push(rel);
                        continue;
                    }
                };
                if meta.is_dir() {
                    for dent in WalkDir::new(&full).into_iter().flatten() {
                        let p = dent.path();
                        let dm = match fs::symlink_metadata(p) {
                            Ok(m) if !m.is_dir() => m,
                            _ => continue,
                        };
                        if let Ok(r) = p.strip_prefix(&target) {
                            let r_str = r.to_string_lossy().replace('\\', "/");
                            if let Ok(entry) = build_manifest_entry(p, r_str, &dm) {
                                entries.push(entry);
                            }
                        }
                    }
                } else if let Ok(entry) = build_manifest_entry(&full, rel.clone(), &meta) {
                    entries.push(entry);
                }
            }
            entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
            AgentResponse::PullManifest { entries, missing }
        }
        AgentRequest::PullChunk {
            root_rel,
            rel_path,
            offset,
            max_bytes,
        } => {
            use std::io::{Read, Seek, SeekFrom};
            let base = match project_dir.as_ref() {
                Some(d) => d,
                None => {
                    return AgentResponse::Error {
                        message: "EnsureProject must be called before PullChunk".to_string(),
                    }
                }
            };
            let target = match resolve_safe_path(base, &root_rel) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let full = match resolve_safe_path(&target, &rel_path) {
                Ok(p) => p,
                Err(e) => return AgentResponse::Error { message: e.to_string() },
            };
            let mut f = match fs::File::open(&full) {
                Ok(f) => f,
                Err(e) => {
                    return AgentResponse::Error {
                        message: format!("Failed to open '{}': {}", rel_path, e),
                    }
                }
            };
            let total_size = f.metadata().map(|m| m.len()).unwrap_or(0);
            if offset > 0 {
                if let Err(e) = f.seek(SeekFrom::Start(offset)) {
                    return AgentResponse::Error {
                        message: format!("Failed to seek '{}': {}", rel_path, e),
                    };
                }
            }
            let cap = max_bytes.min(crate::worker::protocol::LARGE_FILE_CHUNK_BYTES);
            let mut buf = vec![0u8; cap];
            let n = match f.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    return AgentResponse::Error {
                        message: format!("Failed to read '{}': {}", rel_path, e),
                    }
                }
            };
            buf.truncate(n);
            let is_last = n == 0 || (offset + n as u64) >= total_size;
            match crate::worker::protocol::compress_bytes(&buf) {
                Ok(zstd_chunk) => AgentResponse::PullChunk {
                    zstd_chunk,
                    raw_len: n,
                    is_last,
                },
                Err(e) => AgentResponse::Error { message: e.to_string() },
            }
        }
        AgentRequest::Shutdown => AgentResponse::Ack { count: 0, bytes: 0 },
    }
}

fn prune_empty_parents(removed: &Path, stop_at: &Path) {
    let mut curr = removed.parent();
    while let Some(dir) = curr {
        if dir == stop_at || !dir.starts_with(stop_at) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        curr = dir.parent();
    }
}

fn collect_system_status(host_cfg: &WorkerHostConfig) -> AgentResponse {
    let hostname = std::env::var("HOSTNAME")
        .or_else(|_| fs::read_to_string("/etc/hostname").map(|s| s.trim().to_string()))
        .unwrap_or_else(|_| "unknown".to_string());
    let os = std::env::consts::OS.to_string();
    let arch = std::env::consts::ARCH.to_string();
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    let load_avg = fs::read_to_string("/proc/loadavg")
        .ok()
        .map(|s| s.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|| "n/a".to_string());

    let mem_free_mb = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|content| {
            content
                .lines()
                .find(|l| l.starts_with("MemAvailable:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|kb| kb.parse::<u64>().ok())
                .map(|kb| kb / 1024)
        })
        .unwrap_or(0);

    let disk_free_gb = dirs::home_dir()
        .and_then(|h| nix::sys::statvfs::statvfs(&h).ok())
        .map(|st| {
            let bytes = (st.blocks_available() as u128) * (st.fragment_size() as u128);
            (bytes / (1024 * 1024 * 1024)) as u64
        })
        .unwrap_or(0);

    let container_runtime = host_cfg
        .container_runtime
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| crate::worker::config::detect_local_container_runtime(None).ok())
        .unwrap_or_default();

    let mise_bin = host_cfg
        .mise_bin
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(crate::worker::config::detect_local_mise)
        .unwrap_or_default();

    let pkg_manager = host_cfg
        .pkg_manager
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(crate::worker::config::detect_local_pkg_manager)
        .unwrap_or_default();

    AgentResponse::SystemStatus {
        hostname,
        os,
        arch,
        cpus,
        load_avg,
        mem_free_mb,
        disk_free_gb,
        container_runtime,
        mise_bin,
        pkg_manager,
        allow_sys_packages: host_cfg.allow_sys_packages,
    }
}
