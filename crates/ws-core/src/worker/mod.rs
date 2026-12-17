pub mod agent;
pub mod config;
pub mod protocol;
pub mod services;
pub mod ssh;
pub mod ssh_config;
pub mod sync;
pub mod tunnel;
pub mod watch;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use crate::errors::{Result, WSError};
use crate::output::OutputHandler;
use crate::toolchain::{
    analyze_failure, build_mise_exec_cmd, build_mise_install_script, build_sys_pkg_install_script,
    build_sys_pkg_missing_check_script, collect_repo_commands, format_failure_hints,
    format_manual_install_command, render_mise_toml, resolve_toolchain_spec, PkgManager,
    ResolvedToolchainEntry, ResolvedToolchainSpec, ToolchainRegistry,
    TOOLCHAINS_REGISTRY_REL_PATH,
};
use crate::worker::config::{
    resolve_worker, strip_private_for_worker, validate_worker_name, ResolvedWorker, WorkerConfig,
    WorkerHostConfig, WorkerSyncConfig,
};
use crate::worker::services::{
    build_service_ensure_script, build_workspace_services_cleanup_cmd, merge_scoped_services,
    parse_bound_port_from_output, parse_external_url_host_port, service_container_name,
    InfraRegistry, ResolvedInfraEndpoint, ServiceScope, INFRA_REGISTRY_REL_PATH,
};
use crate::worker::protocol::AgentResponse;
use crate::worker::ssh::{shell_escape, HostKeyPolicy, SshSession, REMOTE_PATH_EXPORT};
use crate::worker::ssh_config::resolve_ssh_target;
use crate::worker::sync::{AgentConnection, SyncStats};
use crate::worker::tunnel::{
    get_active_tunnel, parse_services_json_ports, record_mirrored_worker, spawn_detached_tunnel,
    stop_tunnel, PortForwardSpec, TunnelState,
};
use crate::worker::watch::{spawn_detached_watch, stop_watch, WatchState};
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
    pub container_runtime: String,
    pub mise_bin: String,
    pub pkg_manager: String,
    pub allow_sys_packages: bool,
}

#[derive(Debug, Clone)]
pub struct WorkerCapabilities {
    pub os: String,
    pub arch: String,
    pub container_runtime: String,
    pub mise_bin: String,
    pub pkg_manager: String,
    pub allow_sys_packages: bool,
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
                container_runtime,
                mise_bin,
                pkg_manager,
                allow_sys_packages,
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
                container_runtime,
                mise_bin,
                pkg_manager,
                allow_sys_packages,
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

            // Also sync project-level scripts/ directory so ${SCRIPTS_DIR} hooks work remotely
            let scripts_local = manager.config.project_root.join("scripts");
            if scripts_local.is_dir() {
                let _ = agent
                    .sync_directory_with_progress(
                        &scripts_local,
                        "scripts",
                        &[],
                        &[],
                        false,
                        true,
                        None,
                    )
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

        // Keep ws-project.yml and project-level scripts/ in sync on every workspace sync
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
        let scripts_local = manager.config.project_root.join("scripts");
        if scripts_local.is_dir() {
            let _ = agent
                .sync_directory_with_progress(
                    &scripts_local,
                    "scripts",
                    &[],
                    &[],
                    false,
                    true,
                    None,
                )
                .await?;
        }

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
        let label = match repo {
            Some(r) => format!("%{}", r),
            None => format!("@{}", ws_name),
        };
        let res = agent
            .pull_paths_with_progress(&remote_root_rel, &local_dest_dir, paths, Some(&label))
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
    /// spawn the local SSH port-forwarding tunnel daemon and live file-sync watcher,
    /// and return the active `TunnelState` and `WatchState`.
    pub async fn start_remote_services(
        &self,
        manager: &WorkspaceManager,
        ws_name: &str,
        start_ws_args: &[String],
        no_sync: bool,
        no_watch: bool,
        expose_lan: bool,
        client_lan_ip: Option<&str>,
    ) -> Result<(String, Option<TunnelState>, Option<WatchState>)> {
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

        // Ensure backing services (Docker/Podman) and mise toolchains are ready before `ws start -d`
        if let Ok(caps) = self.query_worker_capabilities_with_session(&session).await {
            if !caps.container_runtime.is_empty() {
                let _ = self
                    .ensure_workspace_services_with_session(
                        &session,
                        manager,
                        ws_name,
                        &caps.container_runtime,
                        &remote_project_dir,
                    )
                    .await?;
            }
            if !caps.mise_bin.is_empty() {
                let _ = self
                    .ensure_workspace_toolchains_with_session(
                        &session,
                        manager,
                        ws_name,
                        &caps,
                        &remote_project_dir,
                    )
                    .await?;
            }
        }

        // Probe candidate ports locally so the remote worker allocates ports free on BOTH machines
        // (1:1 mirrored ports). Exclude ports held by this workspace's own active tunnel since
        // `spawn_detached_tunnel` stops it before re-binding.
        let bind_addr = if expose_lan { "0.0.0.0" } else { "127.0.0.1" };
        let own_tunnel_ports: std::collections::HashSet<u16> =
            get_active_tunnel(&ws_dir, &self.resolved.name)
                .map(|ts| ts.forwards.iter().map(|f| f.local_port).collect())
                .unwrap_or_default();
        let slot = crate::env::EnvEngine::get_workspace_slot(
            &manager.config.workspaces_dir,
            ws_name,
        );
        let local_busy_ports = crate::network::probe_local_busy_ports(
            &manager.config.repositories,
            slot,
            bind_addr,
            &own_tunnel_ports,
        );

        // Always start detached on the worker so the daemon survives SSH detach
        let mut remote_args = start_ws_args.to_vec();
        if !remote_args.iter().any(|a| a == "-d" || a == "--daemon") {
            remote_args.push("-d".to_string());
        }
        let base_start_cmd = self.build_remote_ws_cmd(&remote_project_dir, &remote_args);
        let start_cmd = if local_busy_ports.is_empty() {
            base_start_cmd
        } else {
            let csv = local_busy_ports
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!("export WS_EXCLUDE_PORTS={}; {}", csv, base_start_cmd)
        };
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
        let tunnel_lan_ip = if expose_lan { client_lan_ip } else { None };
        let tunnel_state = if !forwards.is_empty() {
            Some(spawn_detached_tunnel(
                &manager.config.project_root,
                &ws_dir,
                ws_name,
                &self.resolved.name,
                &forwards,
                bind_addr,
                tunnel_lan_ip,
            )?)
        } else {
            None
        };

        let watch_state = if !no_watch {
            match spawn_detached_watch(
                &manager.config.project_root,
                &ws_dir,
                ws_name,
                &self.resolved.name,
                !no_sync,
            ) {
                Ok(ws) => Some(ws),
                Err(e) => {
                    crate::output::OutputHandler::print_warning(&format!(
                        "Live file-sync watcher could not start (services are still running): {}",
                        e
                    ));
                    None
                }
            }
        } else {
            None
        };

        Ok((remote_project_dir, tunnel_state, watch_state))
    }

    pub async fn stop_remote_services(
        &self,
        manager: &WorkspaceManager,
        ws_name: &str,
    ) -> Result<()> {
        let (_, ws_dir) = manager.get_workspace_info(ws_name)?;
        stop_tunnel(&ws_dir, &self.resolved.name);
        stop_watch(&ws_dir, &self.resolved.name);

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
        let sys = agent.system_status().await.ok();
        let (remote_project_dir, already_existed) = agent
            .ensure_project(&self.resolved.project_name, &self.resolved.config.remote_root)
            .await?;
        agent.shutdown().await;

        if let Some(AgentResponse::SystemStatus {
            container_runtime, ..
        }) = sys
        {
            if !container_runtime.is_empty() {
                let rm_cmd = format!(
                    "{} && {}",
                    REMOTE_PATH_EXPORT,
                    build_workspace_services_cleanup_cmd(
                        &container_runtime,
                        &self.resolved.project_name,
                        ws_name
                    )
                );
                let _ = session.exec_capture(&rm_cmd).await;
            }
        }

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

    pub async fn query_worker_capabilities_with_session(
        &self,
        session: &SshSession,
    ) -> Result<WorkerCapabilities> {
        let stream = session
            .open_agent_stream(&self.resolved.config.ws_bin)
            .await?;
        let mut agent = AgentConnection::new(stream);
        agent.hello().await?;
        let sys = agent.system_status().await?;
        agent.shutdown().await;

        match sys {
            AgentResponse::SystemStatus {
                os,
                arch,
                container_runtime,
                mise_bin,
                pkg_manager,
                allow_sys_packages,
                ..
            } => Ok(WorkerCapabilities {
                os,
                arch,
                container_runtime,
                mise_bin,
                pkg_manager,
                allow_sys_packages,
            }),
            other => Err(WSError::Worker(format!(
                "Unexpected SystemStatus response: {:?}",
                other
            ))),
        }
    }

    /// Ensure OS system packages declared/detected in `spec` are installed on the worker
    /// (when `caps.allow_sys_packages` is true), or emit a clear manual install warning.
    pub async fn ensure_sys_packages_with_session(
        &self,
        session: &SshSession,
        caps: &WorkerCapabilities,
        spec: &ResolvedToolchainSpec,
    ) -> Result<()> {
        if spec.system_packages.is_empty() {
            return Ok(());
        }
        let Some(pm) = PkgManager::from_str_opt(&caps.pkg_manager) else {
            return Ok(());
        };

        let check_script = format!(
            "{} && {}",
            REMOTE_PATH_EXPORT,
            build_sys_pkg_missing_check_script(pm, &spec.system_packages)
        );
        let (_, missing_out, _) = session.exec_capture(&check_script).await?;
        let missing: Vec<String> = missing_out
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }

        if caps.allow_sys_packages {
            OutputHandler::print_info(&format!(
                "Installing {} OS package(s) on '{}' ({}): {}...",
                missing.len(),
                self.resolved.name,
                pm.as_str(),
                missing.join(", ")
            ));
            let install_script = format!(
                "{} && {}",
                REMOTE_PATH_EXPORT,
                build_sys_pkg_install_script(pm, &spec.system_packages)
            );
            let rc = session.exec_streaming(&install_script, false).await?;
            if rc != 0 {
                let manual = format_manual_install_command(pm, &missing);
                return Err(WSError::Worker(format!(
                    "Failed to install OS packages on '{}' (exit {}). Ensure passwordless sudo is configured or run manually on the worker:\n  {}",
                    self.resolved.name, rc, manual
                )));
            }
        } else {
            let manual = format_manual_install_command(pm, &missing);
            OutputHandler::print_warning(&format!(
                "Worker '{}' is missing OS package(s) ({}) and does not have --allow-sys-packages enabled.\n  Run on the worker: {}\n  (Or re-run 'ws worker enable --allow-sys-packages' on the worker.)",
                self.resolved.name,
                missing.join(", "),
                manual
            ));
        }
        Ok(())
    }

    /// Warm a resolved toolchain spec on the worker (used during `ws worker add` warm-up).
    pub async fn warm_toolchain_with_session(
        &self,
        session: &SshSession,
        caps: &WorkerCapabilities,
        remote_config_path: &str,
        spec: &ResolvedToolchainSpec,
    ) -> Result<()> {
        self.ensure_sys_packages_with_session(session, caps, spec)
            .await?;

        if spec.tools.is_empty() {
            return Ok(());
        }
        if caps.mise_bin.trim().is_empty() {
            return Err(WSError::Worker(format!(
                "Worker '{}' has no 'mise' binary configured. Re-run 'ws worker enable' on the worker.",
                self.resolved.name
            )));
        }

        let toml = render_mise_toml(spec);
        let b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            toml.as_bytes(),
        );
        let parent_dir = std::path::Path::new(remote_config_path)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or(".");
        let write_cmd = format!(
            "mkdir -p {} && printf '%s' {} | base64 -d > {}",
            shell_escape(parent_dir),
            shell_escape(&b64),
            shell_escape(remote_config_path)
        );
        let (wrc, _, werr) = session.exec_capture(&write_cmd).await?;
        if wrc != 0 {
            return Err(WSError::Worker(format!(
                "Failed to write remote mise config '{}': {}",
                remote_config_path,
                werr.trim()
            )));
        }

        let install_script = format!(
            "{} && {}",
            REMOTE_PATH_EXPORT,
            build_mise_install_script(
                &caps.mise_bin,
                remote_config_path,
                &spec.spec_hash,
                &spec.php_extensions,
            )
        );
        let rc = session.exec_streaming(&install_script, false).await?;
        if rc != 0 {
            return Err(WSError::Worker(format!(
                "Failed to install mise toolchain on '{}' (exit {})",
                self.resolved.name, rc
            )));
        }
        Ok(())
    }

    /// Ensure `mise` toolchains + required OS packages for every repository in `ws_name` and
    /// persist `workspaces/<ws>/.ws/toolchains.json` on the worker so remote `ws lifecycle`,
    /// `ws setup`, `ws launch`, `ws exec`, and `ws shell` run inside the mirrored toolchain.
    pub async fn ensure_workspace_toolchains_with_session(
        &self,
        session: &SshSession,
        manager: &WorkspaceManager,
        ws_name: &str,
        caps: &WorkerCapabilities,
        remote_project_dir: &str,
    ) -> Result<ToolchainRegistry> {
        let (meta, ws_dir) = manager.get_workspace_info(ws_name)?;
        let mut registry = ToolchainRegistry::default();

        let mut repo_names: Vec<String> = meta.repositories.keys().cloned().collect();
        repo_names.sort();

        for repo_name in repo_names {
            let repo_state = meta.repositories.get(&repo_name);
            let local_repo_dir = repo_state.map(|s| ws_dir.join(&s.path));
            let repo_cfg = manager.config.repositories.get(&repo_name);
            let extra_cmds = collect_repo_commands(&manager.config, repo_cfg);

            let spec = resolve_toolchain_spec(
                &manager.config.project_root,
                manager.config.toolchain.as_ref(),
                repo_cfg.and_then(|r| r.toolchain.as_ref()),
                local_repo_dir.as_deref(),
                &extra_cmds,
            );

            let config_name = if spec.workspace_scoped {
                "workspace.toml".to_string()
            } else {
                format!("{}.toml", repo_name)
            };
            let remote_cfg_path = format!(
                "{}/workspaces/{}/.ws/mise/{}",
                remote_project_dir, ws_name, config_name
            );

            self.warm_toolchain_with_session(session, caps, &remote_cfg_path, &spec)
                .await?;

            if !spec.tools.is_empty() && !caps.mise_bin.trim().is_empty() {
                let env_map: HashMap<String, String> = spec.env.into_iter().collect();
                registry.toolchains.insert(
                    repo_name,
                    ResolvedToolchainEntry {
                        mise_bin: caps.mise_bin.clone(),
                        config_path: remote_cfg_path,
                        env: env_map,
                    },
                );
            }
        }

        let reg_remote_path = format!(
            "{}/workspaces/{}/{}",
            remote_project_dir, ws_name, TOOLCHAINS_REGISTRY_REL_PATH
        );
        let new_json = serde_json::to_string_pretty(&registry)?;
        let b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            new_json.as_bytes(),
        );
        let write_cmd = format!(
            "mkdir -p {} && printf '%s' {} | base64 -d > {}",
            shell_escape(&format!("{}/workspaces/{}/.ws", remote_project_dir, ws_name)),
            shell_escape(&b64),
            shell_escape(&reg_remote_path)
        );
        let _ = session.exec_capture(&write_cmd).await;

        Ok(registry)
    }

    /// Ensure all required worker-wide, project-scoped, and workspace-scoped backing services
    /// are running & ready on the worker, write `workspaces/<ws>/.ws/infra.json`, and re-run
    /// remote `+configure` when infra endpoints changed so `.env` files stay in sync.
    pub async fn ensure_workspace_services_with_session(
        &self,
        session: &SshSession,
        manager: &WorkspaceManager,
        ws_name: &str,
        runtime: &str,
        remote_project_dir: &str,
    ) -> Result<InfraRegistry> {
        // Fetch worker-host.yml to see worker-wide services
        let (_, host_yaml, _) = session
            .exec_capture("cat ~/.config/ws/worker-host.yml 2>/dev/null || true")
            .await?;
        let worker_host: WorkerHostConfig =
            serde_yaml::from_str(&host_yaml).unwrap_or_default();

        let specs = merge_scoped_services(&manager.config.services, &worker_host.services)?;
        if specs.is_empty() {
            return Ok(InfraRegistry::default());
        }

        let remote_root_parent = std::path::Path::new(remote_project_dir)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or(remote_project_dir);

        let mut registry = InfraRegistry::default();
        for spec in &specs {
            if let Some(ref ext_url) = spec.external_url {
                let (host, port) = parse_external_url_host_port(ext_url, spec.container_port);
                registry.services.insert(
                    spec.name.clone(),
                    ResolvedInfraEndpoint {
                        scope: spec.scope.as_str().to_string(),
                        host,
                        port,
                        url: ext_url.clone(),
                        container: None,
                    },
                );
                continue;
            }

            let cname = service_container_name(
                spec.scope,
                &self.resolved.project_name,
                ws_name,
                &spec.name,
            );
            let data_dir_expr = match spec.scope {
                ServiceScope::Worker => Some(format!(
                    "{}/.ws-services/{}/data",
                    shell_escape(remote_root_parent),
                    shell_escape(&spec.name)
                )),
                ServiceScope::Project => Some(format!(
                    "{}/.ws-services/{}/data",
                    shell_escape(remote_project_dir),
                    shell_escape(&spec.name)
                )),
                ServiceScope::Workspace => None,
            };

            let script = format!(
                "{} && {}",
                REMOTE_PATH_EXPORT,
                build_service_ensure_script(
                    runtime,
                    spec,
                    &cname,
                    data_dir_expr.as_deref(),
                    &self.resolved.project_name,
                    ws_name,
                )
            );
            let (rc, out, err) = session.exec_capture(&script).await?;
            if rc != 0 {
                return Err(WSError::Worker(format!(
                    "Failed to start {} service '{}' on '{}': {}",
                    spec.scope.as_str(),
                    spec.name,
                    self.resolved.name,
                    err.trim()
                )));
            }
            let bound_port =
                parse_bound_port_from_output(&out).unwrap_or(spec.preferred_host_port);
            registry.services.insert(
                spec.name.clone(),
                ResolvedInfraEndpoint {
                    scope: spec.scope.as_str().to_string(),
                    host: "127.0.0.1".to_string(),
                    port: bound_port,
                    url: spec.format_url("127.0.0.1", bound_port),
                    container: Some(cname),
                },
            );
        }

        // Write workspaces/<ws>/.ws/infra.json on the worker and refresh .env if changed
        let new_json = serde_json::to_string_pretty(&registry)?;
        let infra_remote_path = format!(
            "{}/workspaces/{}/{}",
            remote_project_dir, ws_name, INFRA_REGISTRY_REL_PATH
        );
        let (_, prev_json, _) = session
            .exec_capture(&format!(
                "cat {} 2>/dev/null || true",
                shell_escape(&infra_remote_path)
            ))
            .await?;

        if prev_json.trim() != new_json.trim() {
            let b64 = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                new_json.as_bytes(),
            );
            let write_cmd = format!(
                "mkdir -p {} && printf '%s' {} | base64 -d > {}",
                shell_escape(&format!("{}/workspaces/{}/.ws", remote_project_dir, ws_name)),
                shell_escape(&b64),
                shell_escape(&infra_remote_path)
            );
            let _ = session.exec_capture(&write_cmd).await;

            // Re-run +configure on worker so worktree .env files reflect updated INFRA_* values
            let cfg_cmd = self.build_remote_ws_cmd(
                remote_project_dir,
                &[
                    "lifecycle".to_string(),
                    format!("@{}", ws_name),
                    "run".to_string(),
                    "+configure".to_string(),
                ],
            );
            let _ = session.exec_capture(&cfg_cmd).await;
        }

        Ok(registry)
    }

    pub async fn exec_with_toolchain_with_session(
        &self,
        session: &SshSession,
        entry: Option<&ResolvedToolchainEntry>,
        pkg_manager: Option<&str>,
        remote_repo_dir: &str,
        ws_name: &str,
        repo_name: &str,
        infra: &InfraRegistry,
        command: &[String],
        interactive_pty: bool,
    ) -> Result<i32> {
        let mut env_vars = infra.to_env_vars();
        env_vars.insert("WS_WORKSPACE".to_string(), ws_name.to_string());
        env_vars.insert("WS_REPO".to_string(), repo_name.to_string());
        if let Some(tc) = entry {
            for (k, v) in &tc.env {
                env_vars.insert(k.clone(), v.clone());
            }
        }
        let user_cmd = command
            .iter()
            .map(|a| shell_escape(a))
            .collect::<Vec<_>>()
            .join(" ");
        let cmd_str = format!("set -a; [ -f .env ] && . ./.env; set +a; {}", user_cmd);
        let exec_cmd = if let Some(tc) = entry {
            format!(
                "{} && {}",
                REMOTE_PATH_EXPORT,
                build_mise_exec_cmd(
                    &tc.mise_bin,
                    &tc.config_path,
                    remote_repo_dir,
                    &env_vars,
                    &cmd_str,
                )
            )
        } else {
            let mut prefix = vec![format!("cd {}", shell_escape(remote_repo_dir))];
            for (k, v) in &env_vars {
                prefix.push(format!("export {}={}", k, shell_escape(v)));
            }
            format!("{} && {}; {}", REMOTE_PATH_EXPORT, prefix.join("; "), cmd_str)
        };
        let (rc, tail) = session
            .exec_streaming_with_tail(&exec_cmd, interactive_pty)
            .await?;
        if rc != 0 {
            let hints = analyze_failure(&tail, pkg_manager);
            if let Some(msg) = format_failure_hints(&hints) {
                OutputHandler::print_warning(&msg);
            }
        }
        Ok(rc)
    }

    pub async fn shell_with_toolchain_with_session(
        &self,
        session: &SshSession,
        entry: Option<&ResolvedToolchainEntry>,
        remote_workdir: &str,
        ws_name: &str,
        repo_name: &str,
        infra: &InfraRegistry,
    ) -> Result<i32> {
        let mut env_vars = infra.to_env_vars();
        env_vars.insert("WS_WORKSPACE".to_string(), ws_name.to_string());
        env_vars.insert("WS_REPO".to_string(), repo_name.to_string());
        if let Some(tc) = entry {
            for (k, v) in &tc.env {
                env_vars.insert(k.clone(), v.clone());
            }
        }
        let shell_cmd =
            "set -a; [ -f .env ] && . ./.env; set +a; if command -v bash >/dev/null 2>&1; then exec bash -l; else exec sh; fi";
        let exec_cmd = if let Some(tc) = entry {
            format!(
                "{} && {}",
                REMOTE_PATH_EXPORT,
                build_mise_exec_cmd(
                    &tc.mise_bin,
                    &tc.config_path,
                    remote_workdir,
                    &env_vars,
                    shell_cmd,
                )
            )
        } else {
            let mut prefix = vec![format!("cd {}", shell_escape(remote_workdir))];
            for (k, v) in &env_vars {
                prefix.push(format!("export {}={}", k, shell_escape(v)));
            }
            format!("{} && {}; {}", REMOTE_PATH_EXPORT, prefix.join("; "), shell_cmd)
        };
        session.exec_streaming(&exec_cmd, true).await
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
