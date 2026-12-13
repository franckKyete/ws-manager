use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};

use crate::errors::{Result, WSError};
use crate::utils::get_iso_timestamp;
use crate::worker::config::{resolve_worker, ResolvedWorker};
use crate::worker::ssh::{HostKeyPolicy, SshSession};
use crate::worker::ssh_config::resolve_ssh_target;
use crate::worker::sync::{build_globset, AgentConnection};
use crate::worker::tunnel::{
    is_pid_alive, terminate_pid, watch_state_path, workers_meta_dir,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchState {
    pub worker: String,
    pub workspace: String,
    pub pid: u32,
    pub started_at: String,
}

pub fn get_active_watch(workspace_dir: &Path, worker_name: &str) -> Option<WatchState> {
    let path = watch_state_path(workspace_dir, worker_name);
    if !path.is_file() {
        return None;
    }
    let state: WatchState = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())?;
    if is_pid_alive(state.pid) {
        Some(state)
    } else {
        let _ = fs::remove_file(&path);
        None
    }
}

pub fn list_active_watchers(workspace_dir: &Path) -> Vec<WatchState> {
    let dir = workers_meta_dir(workspace_dir);
    let mut out = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(worker_name) = name.strip_suffix("-watch.json") {
            if let Some(st) = get_active_watch(workspace_dir, worker_name) {
                out.push(st);
            }
        }
    }
    out
}

pub fn stop_watch(workspace_dir: &Path, worker_name: &str) -> bool {
    let path = watch_state_path(workspace_dir, worker_name);
    if let Some(st) = get_active_watch(workspace_dir, worker_name) {
        terminate_pid(st.pid);
        let _ = fs::remove_file(&path);
        true
    } else {
        let _ = fs::remove_file(&path);
        false
    }
}

pub fn stop_all_watchers(workspace_dir: &Path) {
    for st in list_active_watchers(workspace_dir) {
        stop_watch(workspace_dir, &st.worker);
    }
}

pub fn spawn_detached_watch(
    project_root: &Path,
    workspace_dir: &Path,
    workspace_name: &str,
    worker_name: &str,
) -> Result<WatchState> {
    stop_watch(workspace_dir, worker_name);

    let meta_dir = workers_meta_dir(workspace_dir);
    fs::create_dir_all(&meta_dir)?;
    let log_path = meta_dir.join(format!("{}-watch.log", worker_name));
    let log_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    let log_err = log_file.try_clone()?;

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("_worker-daemon")
        .arg("watch")
        .arg("--project")
        .arg(project_root)
        .arg("--workspace-dir")
        .arg(workspace_dir)
        .arg("--workspace")
        .arg(workspace_name)
        .arg("--worker")
        .arg(worker_name)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    let child = cmd.spawn().map_err(|e| {
        WSError::Worker(format!("Failed to spawn background watch daemon: {}", e))
    })?;
    let pid = child.id();

    let state_path = watch_state_path(workspace_dir, worker_name);
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if state_path.is_file() {
            if let Ok(content) = fs::read_to_string(&state_path) {
                if let Ok(st) = serde_json::from_str::<WatchState>(&content) {
                    if st.pid == pid {
                        return Ok(st);
                    }
                }
            }
        }
        if !is_pid_alive(pid) {
            let log_hint = fs::read_to_string(&log_path).unwrap_or_default();
            return Err(WSError::Worker(format!(
                "Watch daemon exited early: {}",
                log_hint.trim()
            )));
        }
    }

    Err(WSError::Worker(format!(
        "Timed out waiting for watch daemon to start (see '{}')",
        log_path.display()
    )))
}

struct RepoWatchFilter {
    local_dir: PathBuf,
    remote_rel: String,
    gitignore: Gitignore,
}

fn build_repo_gitignore(repo_dir: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(repo_dir);
    let gi_path = repo_dir.join(".gitignore");
    if gi_path.is_file() {
        let _ = builder.add(&gi_path);
    }
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// Run the realtime file-sync watcher (used for both foreground and detached daemon modes).
pub async fn run_watch_loop(
    project_root: &Path,
    workspace_dir: &Path,
    workspace_name: &str,
    worker_name: &str,
    repo_dirs: Vec<(String, PathBuf)>, // (checkout_rel_name, local_path)
    write_pid_state: bool,
) -> Result<()> {
    let resolved: ResolvedWorker = resolve_worker(project_root, Some(worker_name))?;
    let ssh_target = resolve_ssh_target(&resolved.config)?;
    let session = SshSession::connect(&ssh_target, HostKeyPolicy::default()).await?;

    let stream = session.open_agent_stream(&resolved.config.ws_bin).await?;
    let mut agent = AgentConnection::new(stream);
    agent.hello().await?;
    agent
        .ensure_project(&resolved.project_name, &resolved.config.remote_root)
        .await?;

    let exclude_set = build_globset(&resolved.sync.exclude)?;
    let include_set = build_globset(&resolved.sync.include)?;

    let filters: Vec<RepoWatchFilter> = repo_dirs
        .into_iter()
        .map(|(checkout, local_dir)| RepoWatchFilter {
            gitignore: build_repo_gitignore(&local_dir),
            remote_rel: format!("workspaces/{}/{}", workspace_name, checkout),
            local_dir,
        })
        .collect();

    // Perform an initial delta sync so the worker starts warm.
    for f in &filters {
        let _ = agent
            .sync_directory(
                &f.local_dir,
                &f.remote_rel,
                &resolved.sync.exclude,
                &resolved.sync.include,
                true,
                true,
            )
            .await;
    }

    let state_path = watch_state_path(workspace_dir, worker_name);
    if write_pid_state {
        let meta_dir = workers_meta_dir(workspace_dir);
        fs::create_dir_all(&meta_dir)?;
        let st = WatchState {
            worker: worker_name.to_string(),
            workspace: workspace_name.to_string(),
            pid: std::process::id(),
            started_at: get_iso_timestamp(),
        };
        fs::write(&state_path, serde_json::to_string_pretty(&st)?)?;
    }

    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher: RecommendedWatcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })
    .map_err(|e| WSError::Worker(format!("Failed to initialize file watcher: {}", e)))?;

    for f in &filters {
        if f.local_dir.exists() {
            watcher
                .watch(&f.local_dir, RecursiveMode::Recursive)
                .map_err(|e| {
                    WSError::Worker(format!(
                        "Failed to watch '{}': {}",
                        f.local_dir.display(),
                        e
                    ))
                })?;
        }
    }

    println!(
        "Watching @{} -> worker '{}' ({} repo(s)). Press Ctrl+C to stop.",
        workspace_name,
        worker_name,
        filters.len()
    );

    let debounce = Duration::from_millis(150);
    let mut pending: HashMap<usize, HashSet<String>> = HashMap::new();
    let mut last_event: Option<Instant> = None;

    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        // Drain notify events without blocking the async runtime
        while let Ok(evt_res) = rx.try_recv() {
            if let Ok(evt) = evt_res {
                if matches!(evt.kind, EventKind::Access(_)) {
                    continue;
                }
                for path in evt.paths {
                    for (idx, f) in filters.iter().enumerate() {
                        if let Ok(rel) = path.strip_prefix(&f.local_dir) {
                            let rel_str = rel.to_string_lossy().replace('\\', "/");
                            if rel_str.is_empty()
                                || rel_str == ".git"
                                || rel_str.starts_with(".git/")
                            {
                                continue;
                            }
                            let is_dir = path.is_dir();
                            let forced_inc = include_set.is_match(&rel_str);
                            if !forced_inc {
                                if exclude_set.is_match(&rel_str) {
                                    continue;
                                }
                                if f.gitignore
                                    .matched_path_or_any_parents(&path, is_dir)
                                    .is_ignore()
                                {
                                    continue;
                                }
                            }
                            pending.entry(idx).or_default().insert(rel_str);
                            last_event = Some(Instant::now());
                        }
                    }
                }
            }
        }

        if let Some(ts) = last_event {
            if ts.elapsed() >= debounce && !pending.is_empty() {
                let drained = std::mem::take(&mut pending);
                last_event = None;
                for (idx, rel_paths) in drained {
                    let f = &filters[idx];
                    let mut changed = Vec::new();
                    let mut deleted = Vec::new();
                    for rel in rel_paths {
                        let full = f.local_dir.join(&rel);
                        match fs::symlink_metadata(&full) {
                            Ok(m) if !m.is_dir() => changed.push(rel),
                            Err(_) => deleted.push(rel),
                            _ => {}
                        }
                    }
                    if changed.is_empty() && deleted.is_empty() {
                        continue;
                    }
                    match agent
                        .push_incremental_paths(&f.local_dir, &f.remote_rel, &changed, &deleted)
                        .await
                    {
                        Ok(stats) => {
                            if stats.uploaded_files > 0 || stats.deleted_files > 0 {
                                println!(
                                    "[watch] synced {} updated, {} deleted to '{}'",
                                    stats.uploaded_files, stats.deleted_files, worker_name
                                );
                            }
                        }
                        Err(e) => {
                            eprintln!("[watch] sync error: {}", e);
                        }
                    }
                }
            }
        }

        #[cfg(unix)]
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            _ = tokio::signal::ctrl_c() => break,
            _ = sigterm.recv() => break,
        }
        #[cfg(not(unix))]
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            _ = tokio::signal::ctrl_c() => break,
        }
    }

    agent.shutdown().await;
    session.close().await;
    if write_pid_state {
        let _ = fs::remove_file(&state_path);
    }
    Ok(())
}
