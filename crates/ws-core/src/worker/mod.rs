pub mod agent;
pub mod config;
pub mod protocol;
pub mod ssh;
pub mod ssh_config;
pub mod sync;
pub mod tunnel;
pub mod watch;

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use crate::errors::{Result, WSError};
use crate::worker::config::{
    resolve_worker, strip_private_for_worker, validate_worker_name, ResolvedWorker, WorkerConfig,
    WorkerSyncConfig,
};
use crate::worker::protocol::AgentResponse;
use crate::worker::ssh::{shell_escape, HostKeyPolicy, SshSession, REMOTE_PATH_EXPORT};
use crate::worker::ssh_config::resolve_ssh_target;
use crate::worker::sync::{AgentConnection, SyncStats};
use crate::worker::tunnel::{
    parse_services_json_ports, record_mirrored_worker, spawn_detached_tunnel, stop_tunnel,
    PortForwardSpec, TunnelState,
};
use crate::WorkspaceManager;

#[derive(Debug, Clone)]
pub struct WorkerStatusReport {
    pub worker_name: String,
    pub host: String,
    pub ws_version: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub cpus: usize,
    pub load_avg: String,
    pub mem_free_mb: u64,
    pub disk_free_gb: u64,
}

#[derive(Debug, Clone)]
pub struct BootstrapReport {
    pub remote_project_dir: String,
    pub already_existed: bool,
    pub stats: SyncStats,
    pub elapsed_ms: u128,
}

pub struct WorkerOrchestrator {
    pub resolved: ResolvedWorker,
    pub policy: HostKeyPolicy,
}

impl WorkerOrchestrator {
    pub fn from_project(
        project_root: &std::path::Path,
        explicit_worker: Option<&str>,
    ) -> Result<Self> {
        let resolved = resolve_worker(project_root, explicit_worker)?;
        Ok(Self {
            resolved,
            policy: HostKeyPolicy::default(),
        })
    }

    pub fn with_resolved(resolved: ResolvedWorker, policy: HostKeyPolicy) -> Self {
        Self { resolved, policy }
    }

    /// Establish a live SSH connection and complete the `ws _worker-agent` handshake
    /// (verifying both SSH access and that the worker has opted in via `ws worker enable`).
    pub async fn verify_config(
        name: &str,
        config: &WorkerConfig,
        policy: HostKeyPolicy,
    ) -> Result<WorkerStatusReport> {
        validate_worker_name(name)?;
        let resolved = ResolvedWorker {
            name: name.to_string(),
            config: config.clone(),
            project_name: String::new(),
            sync: WorkerSyncConfig::default(),
        };
        let orch = Self::with_resolved(resolved, policy);
        orch.status().await
    }

    pub async fn connect(&self) -> Result<SshSession> {
        let target = resolve_ssh_target(&self.resolved.config)?;
        SshSession::connect(&target, self.policy.clone()).await
    }

    pub async fn status(&self) -> Result<WorkerStatusReport> {
        let session = self.connect().await?;
        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        let ws_version = agent.hello().await?;
        let sys = agent.system_status().await?;
        agent.shutdown().await;
        session.close().await;

        match sys {
            AgentResponse::SystemStatus {
                hostname,
                os,
                arch,
                cpus,
                load_avg,
                mem_free_mb,
                disk_free_gb,
            } => Ok(WorkerStatusReport {
                worker_name: self.resolved.name.clone(),
                host: self.resolved.config.host.clone(),
                ws_version,
                hostname,
                os,
                arch,
                cpus,
                load_avg,
                mem_free_mb,
                disk_free_gb,
            }),
            other => Err(WSError::Worker(format!(
                "Unexpected status response: {:?}",
                other
            ))),
        }
    }

    /// Push `ws-project.yml` (with `private:` stripped), `files/`, and `bares/` to the worker.
    pub async fn bootstrap_project(&self, manager: &WorkspaceManager) -> Result<BootstrapReport> {
        let started = Instant::now();
        let session = self.connect().await?;
        let report = self.bootstrap_project_with_session(&session, manager).await;
        session.close().await;
        let (remote_project_dir, already_existed, stats) = report?;
        Ok(BootstrapReport {
            remote_project_dir,
            already_existed,
            stats,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }

    async fn bootstrap_project_with_session(
        &self,
        session: &SshSession,
        manager: &WorkspaceManager,
    ) -> Result<(String, bool, SyncStats)> {
        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        agent.hello().await?;
        let (remote_project_dir, already_existed) = agent
            .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
            .await?;

        let mut total_stats = SyncStats::default();

        // 1. Push ws-project.yml with private: stripped and worker env overrides applied
        let config_path = manager
            .config
            .config_file_path
            .clone()
            .unwrap_or_else(|| manager.config.project_root.join("ws-project.yml"));
        if config_path.is_file() {
            let raw = fs::read_to_string(&config_path)?;
            let sanitized = strip_private_for_worker(&raw, &self.resolved.config.env)?;
            let bytes = sanitized.into_bytes();
            let raw_len = bytes.len() as u64;
            agent
                .push_single_file("", "ws-project.yml", bytes, 0o644)
                .await?;
            total_stats.uploaded_files += 1;
            total_stats.uploaded_bytes_raw += raw_len;
        }

        // 2. Sync files/ directory if present
        let files_dir = manager.config.project_root.join("files");
        if files_dir.is_dir() {
            let st = agent
                .sync_directory_with_progress(&files_dir, "files", &[], &[], false, true, Some("files/"))
                .await?;
            total_stats.merge(st);
        }

        // 3. Sync bare repositories (excluding worktrees/ metadata so worker worktrees stay intact)
        let bare_excludes = vec!["worktrees".to_string(), "worktrees/**".to_string()];
        for repo_cfg in manager.config.repositories.values() {
            let bare_local = if repo_cfg.bare.is_absolute() {
                repo_cfg.bare.clone()
            } else {
                manager.config.project_root.join(&repo_cfg.bare)
            };
            if !bare_local.is_dir() {
                continue;
            }
            let bare_rel = repo_cfg.bare.to_string_lossy().replace('\\', "/");
            let st = agent
                .sync_directory_with_progress(
                    &bare_local,
                    &bare_rel,
                    &bare_excludes,
                    &[],
                    false,
                    false,
                    Some(&bare_rel),
                )
                .await?;
            total_stats.merge(st);
        }

        agent.shutdown().await;
        Ok((remote_project_dir, already_existed, total_stats))
    }

    /// Ensure project is bootstrapped and remote workspace exists on the worker.
    pub async fn ensure_remote_workspace_with_session(
        &self,
        session: &SshSession,
        manager: &WorkspaceManager,
        ws_name: &str,
        sync_git: bool,
    ) -> Result<String> {
        let (meta, ws_dir) = manager.get_workspace_info(ws_name)?;

        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        agent.hello().await?;
        let (remote_project_dir, already_existed) = agent
            .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
            .await?;
        agent.shutdown().await;

        if !already_existed {
            let _ = self
                .bootstrap_project_with_session(session, manager)
                .await?;
        }

        // Check if remote workspace exists
        let check_cmd = format!(
            "test -f {}/workspaces/{}/workspace.yml",
            shell_escape(&remote_project_dir),
            shell_escape(ws_name)
        );
        let (code, _, _) = session.exec_capture(&check_cmd).await?;
        let remote_ws_exists = code == 0;

        if !remote_ws_exists || sync_git {
            // Sync bare repos for this workspace's repositories so branches/commits exist remotely
            let stream = session
                .open_agent_stream(&self.resolved.config.ws_bin)
                .await?;
            let mut agent = AgentConnection::new(stream);
            agent.hello().await?;
            agent
                .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
                .await?;

            // Also keep ws-project.yml up to date
            let config_path = manager
                .config
                .config_file_path
                .clone()
                .unwrap_or_else(|| manager.config.project_root.join("ws-project.yml"));
            if config_path.is_file() {
                let raw = fs::read_to_string(&config_path)?;
                let sanitized = strip_private_for_worker(&raw, &self.resolved.config.env)?;
                agent
                    .push_single_file("", "ws-project.yml", sanitized.into_bytes(), 0o644)
                    .await?;
            }

            let bare_excludes = vec!["worktrees".to_string(), "worktrees/**".to_string()];
            for repo_name in meta.repositories.keys() {
                if let Some(repo_cfg) = manager.config.repositories.get(repo_name) {
                    let bare_local = if repo_cfg.bare.is_absolute() {
                        repo_cfg.bare.clone()
                    } else {
                        manager.config.project_root.join(&repo_cfg.bare)
                    };
                    if bare_local.is_dir() {
                        let bare_rel = repo_cfg.bare.to_string_lossy().replace('\\', "/");
                        let _ = agent
                            .sync_directory_with_progress(
                                &bare_local,
                                &bare_rel,
                                &bare_excludes,
                                &[],
                                false,
                                false,
                                Some(&bare_rel),
                            )
                            .await?;
                    }
                }
            }
            agent.shutdown().await;
        }

        if !remote_ws_exists {
            // Create remote workspace matching local repo branches.
            // Note: flags (--no-tmux, --yes) must precede trailing %repo specs in `ws create`.
            let mut create_parts = vec![
                shell_escape(&self.resolved.config.ws_bin),
                "create".to_string(),
                shell_escape(&format!("@{}", ws_name)),
                "--no-tmux".to_string(),
                "--yes".to_string(),
            ];
            for (repo_name, repo_state) in &meta.repositories {
                create_parts.push(shell_escape(&format!(
                    "%{}:{}:existing",
                    repo_name, repo_state.branch
                )));
            }

            let create_cmd = format!(
                "{} && cd {} && {}",
                REMOTE_PATH_EXPORT,
                shell_escape(&remote_project_dir),
                create_parts.join(" ")
            );
            let (rc, _out, err) = session.exec_capture(&create_cmd).await?;
            if rc != 0 {
                return Err(WSError::Worker(format!(
                    "Failed to create remote workspace '@{}' on '{}': {}",
                    ws_name,
                    self.resolved.name,
                    err.trim()
                )));
            }

            // Run built-in configure stage on worker so .env files resolve worker paths
            let cfg_cmd = format!(
                "{} && cd {} && {} lifecycle {} run +configure",
                REMOTE_PATH_EXPORT,
                shell_escape(&remote_project_dir),
                shell_escape(&self.resolved.config.ws_bin),
                shell_escape(&format!("@{}", ws_name))
            );
            let _ = session.exec_capture(&cfg_cmd).await;
        }

        let _ = record_mirrored_worker(&ws_dir, &self.resolved.name, &remote_project_dir);
        Ok(remote_project_dir)
    }

    /// Sync working-tree deltas for a workspace (or subset of repos) to the worker.
    pub async fn sync_workspace_with_session(
        &self,
        session: &SshSession,
        manager: &WorkspaceManager,
        ws_name: &str,
        repos_filter: Option<&[String]>,
        sync_git: bool,
    ) -> Result<(String, SyncStats, u128)> {
        let started = Instant::now();
        let remote_project_dir = self
            .ensure_remote_workspace_with_session(session, manager, ws_name, sync_git)
            .await?;
        let (meta, ws_dir) = manager.get_workspace_info(ws_name)?;

        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        agent.hello().await?;
        agent
            .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
            .await?;

        let mut total = SyncStats::default();
        for (repo_name, repo_state) in &meta.repositories {
            if let Some(filter) = repos_filter {
                if !filter.is_empty() && !filter.iter().any(|r| r == repo_name) {
                    continue;
                }
            }
            let local_repo_dir = ws_dir.join(&repo_state.path);
            if !local_repo_dir.is_dir() {
                continue;
            }
            let remote_rel = format!("workspaces/{}/{}", ws_name, repo_state.path);
            let label = format!("%{}", repo_name);
            let st = agent
                .sync_directory_with_progress(
                    &local_repo_dir,
                    &remote_rel,
                    &self.resolved.sync.exclude,
                    &self.resolved.sync.include,
                    true,
                    true,
                    Some(&label),
                )
                .await?;
            total.merge(st);
        }

        agent.shutdown().await;
        let _ = record_mirrored_worker(&ws_dir, &self.resolved.name, &remote_project_dir);
        Ok((remote_project_dir, total, started.elapsed().as_millis()))
    }

    pub async fn sync_workspace(
        &self,
        manager: &WorkspaceManager,
        ws_name: &str,
        repos_filter: Option<&[String]>,
        sync_git: bool,
    ) -> Result<(String, SyncStats, u128)> {
        let session = self.connect().await?;
        let res = self
            .sync_workspace_with_session(&session, manager, ws_name, repos_filter, sync_git)
            .await;
        session.close().await;
        res
    }

    pub async fn pull_artifacts_with_session(
        &self,
        session: &SshSession,
        manager: &WorkspaceManager,
        ws_name: &str,
        repo: Option<&str>,
        paths: &[String],
    ) -> Result<(usize, u64, Vec<String>)> {
        let (meta, ws_dir) = manager.get_workspace_info(ws_name)?;
        let (remote_root_rel, local_dest_dir) = if let Some(repo_name) = repo {
            let repo_state = meta.repositories.get(repo_name).ok_or_else(|| {
                WSError::RepoNotInWorkspace(format!(
                    "Repository '%{}' is not in workspace '@{}'",
                    repo_name, ws_name
                ))
            })?;
            (
                format!("workspaces/{}/{}", ws_name, repo_state.path),
                ws_dir.join(&repo_state.path),
            )
        } else {
            (format!("workspaces/{}", ws_name), ws_dir)
        };

        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        agent.hello().await?;
        agent
            .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
            .await?;
        let res = agent
            .pull_paths(&remote_root_rel, &local_dest_dir, paths)
            .await?;
        agent.shutdown().await;
        Ok(res)
    }

    pub async fn pull_artifacts(
        &self,
        manager: &WorkspaceManager,
        ws_name: &str,
        repo: Option<&str>,
        paths: &[String],
    ) -> Result<(usize, u64, Vec<String>)> {
        let session = self.connect().await?;
        let res = self
            .pull_artifacts_with_session(&session, manager, ws_name, repo, paths)
            .await;
        session.close().await;
        res
    }

    pub fn build_remote_ws_cmd(&self, remote_project_dir: &str, ws_args: &[String]) -> String {
        let escaped: Vec<String> = ws_args.iter().map(|a| shell_escape(a)).collect();
        format!(
            "{} && cd {} && {} {}",
            REMOTE_PATH_EXPORT,
            shell_escape(remote_project_dir),
            shell_escape(&self.resolved.config.ws_bin),
            escaped.join(" ")
        )
    }

    /// Start services on the worker detached, read remote `.ws/services.json`,
    /// spawn the local SSH port-forwarding tunnel daemon, and return the active `TunnelState`.
    pub async fn start_remote_services(
        &self,
        manager: &WorkspaceManager,
        ws_name: &str,
        start_ws_args: &[String],
        no_sync: bool,
    ) -> Result<(String, Option<TunnelState>)> {
        let (_, ws_dir) = manager.get_workspace_info(ws_name)?;
        let session = self.connect().await?;

        let remote_project_dir = if no_sync {
            self.ensure_remote_workspace_with_session(&session, manager, ws_name, false)
                .await?
        } else {
            let (dir, _, _) = self
                .sync_workspace_with_session(&session, manager, ws_name, None, false)
                .await?;
            dir
        };

        // Always start detached on the worker so the daemon survives SSH detach
        let mut remote_args = start_ws_args.to_vec();
        if !remote_args.iter().any(|a| a == "-d" || a == "--daemon") {
            remote_args.push("-d".to_string());
        }
        let start_cmd = self.build_remote_ws_cmd(&remote_project_dir, &remote_args);
        let rc = session.exec_streaming(&start_cmd, false).await?;
        if rc != 0 {
            session.close().await;
            return Err(WSError::Worker(format!(
                "Remote 'ws start' on '{}' exited with status {}",
                self.resolved.name, rc
            )));
        }

        // Read remote .ws/services.json to discover ports to forward
        let cat_cmd = format!(
            "cat {}/workspaces/{}/.ws/services.json 2>/dev/null || true",
            shell_escape(&remote_project_dir),
            shell_escape(ws_name)
        );
        let (_, services_json, _) = session.exec_capture(&cat_cmd).await?;
        session.close().await;

        let forwards: Vec<PortForwardSpec> = parse_services_json_ports(&services_json);
        let tunnel_state = if !forwards.is_empty() {
            Some(spawn_detached_tunnel(
                &manager.config.project_root,
                &ws_dir,
                ws_name,
                &self.resolved.name,
                &forwards,
            )?)
        } else {
            None
        };

        Ok((remote_project_dir, tunnel_state))
    }

    pub async fn stop_remote_services(
        &self,
        manager: &WorkspaceManager,
        ws_name: &str,
    ) -> Result<()> {
        let (_, ws_dir) = manager.get_workspace_info(ws_name)?;
        stop_tunnel(&ws_dir, &self.resolved.name);

        let session = self.connect().await?;
        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        agent.hello().await?;
        let (remote_project_dir, _) = agent
            .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
            .await?;
        agent.shutdown().await;

        let cmd = self.build_remote_ws_cmd(
            &remote_project_dir,
            &["stop".to_string(), format!("@{}", ws_name)],
        );
        let _ = session.exec_streaming(&cmd, false).await?;
        session.close().await;
        Ok(())
    }

    pub async fn cleanup_remote_workspace(&self, ws_name: &str) -> Result<()> {
        let session = self.connect().await?;
        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        agent.hello().await?;
        let (remote_project_dir, already_existed) = agent
            .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
            .await?;
        agent.shutdown().await;

        if already_existed {
            let cmd = self.build_remote_ws_cmd(
                &remote_project_dir,
                &[
                    "end".to_string(),
                    format!("@{}", ws_name),
                    "--force".to_string(),
                    "--no-tmux".to_string(),
                ],
            );
            let _ = session.exec_capture(&cmd).await?;
        }
        session.close().await;
        Ok(())
    }

    pub fn workspace_repo_dirs(
        manager: &WorkspaceManager,
        ws_name: &str,
    ) -> Result<(PathBuf, Vec<(String, PathBuf)>)> {
        let (meta, ws_dir) = manager.get_workspace_info(ws_name)?;
        let dirs = meta
            .repositories
            .values()
            .map(|r| (r.path.clone(), ws_dir.join(&r.path)))
            .collect();
        Ok((ws_dir, dirs))
    }
}
