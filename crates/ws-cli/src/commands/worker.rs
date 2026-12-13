use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::PathBuf;

use comfy_table::{presets::UTF8_FULL_CONDENSED, ContentArrangement, Table};
use dialoguer::{theme::ColorfulTheme, Confirm, MultiSelect, Select};
use ws_core::output::OutputHandler;
use ws_core::registry::list_registered_projects;
use ws_core::utils::get_iso_timestamp;
use ws_core::worker::agent::run_stdio_agent;
use ws_core::worker::config::{
    add_worker, check_local_sshd, detect_local_container_runtime, detect_local_sshd_port,
    load_global_workers, load_worker_host_config, remove_worker, save_worker_host_config,
    validate_worker_name, worker_host_config_path, WorkerConfig, WorkerHostConfig,
};
use ws_core::worker::container::{container_name, resolve_container_spec, ResolvedContainerSpec};
use ws_core::worker::ssh::HostKeyPolicy;
use ws_core::worker::ssh_config::current_username;
use ws_core::worker::sync::SyncStats;
use ws_core::worker::tunnel::{
    get_active_tunnel, list_active_tunnels, load_workspace_workers_state, run_tunnel_daemon,
    stop_all_tunnels, stop_tunnel, PortForwardSpec,
};
use ws_core::worker::watch::{
    list_active_watchers, run_watch_loop, spawn_detached_watch, stop_all_watchers, stop_watch,
};
use ws_core::worker::WorkerOrchestrator;
use ws_core::WorkspaceManager;

use crate::cli::{WorkerAction, WorkerDaemonAction};
use crate::helpers::{parse_repo_token, resolve_ws_and_repo_args};

/// Returns `Some(Some(name))` for `-w <name>`, `Some(None)` for `--remote`, or `None` for local.
pub fn resolve_worker_flag<'a>(
    worker: Option<&'a str>,
    remote: bool,
) -> Option<Option<&'a str>> {
    if let Some(name) = worker {
        Some(Some(name))
    } else if remote {
        Some(None)
    } else {
        None
    }
}

fn run_async<F, T>(fut: F) -> Result<T, String>
where
    F: std::future::Future<Output = ws_core::errors::Result<T>>,
{
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| format!("Failed to initialize async runtime: {}", e))?;
    rt.block_on(fut).map_err(|e| e.to_string())
}

fn format_sync_summary(worker: &str, stats: &SyncStats, elapsed_ms: u128) -> String {
    if stats.uploaded_files == 0 && stats.deleted_files == 0 {
        format!(
            "Worker '{}' is already up to date ({} files, {}ms).",
            worker, stats.unchanged_files, elapsed_ms
        )
    } else {
        let kb = (stats.uploaded_bytes_compressed as f64) / 1024.0;
        format!(
            "Synced {} file(s) ({:.1} KB compressed), deleted {} file(s) on '{}' in {}ms.",
            stats.uploaded_files, kb, stats.deleted_files, worker, elapsed_ms
        )
    }
}

pub fn execute_internal_worker_agent() -> Result<(), String> {
    run_async(run_stdio_agent())
}

pub fn execute_internal_worker_daemon(action: WorkerDaemonAction) -> Result<(), String> {
    match action {
        WorkerDaemonAction::Tunnel {
            project,
            workspace_dir,
            workspace,
            worker,
            forwards,
        } => {
            let specs: Vec<PortForwardSpec> = serde_json::from_str(&forwards)
                .map_err(|e| format!("Invalid forwards JSON: {}", e))?;
            run_async(run_tunnel_daemon(
                &project,
                &workspace_dir,
                &workspace,
                &worker,
                specs,
            ))
        }
        WorkerDaemonAction::Watch {
            project,
            workspace_dir,
            workspace,
            worker,
        } => {
            let app_cfg = ws_core::ConfigLoader::load_config(
                Some(&project.join("ws-project.yml")),
                None,
                false,
            )
            .map_err(|e| e.to_string())?;
            let manager = WorkspaceManager::new(app_cfg, None);
            let (_, repo_dirs) =
                WorkerOrchestrator::workspace_repo_dirs(&manager, &workspace)
                    .map_err(|e| e.to_string())?;
            run_async(run_watch_loop(
                &project,
                &workspace_dir,
                &workspace,
                &worker,
                repo_dirs,
                true,
            ))
        }
    }
}

pub fn execute_worker_action(
    manager: &WorkspaceManager,
    action: Option<WorkerAction>,
) -> Result<(), String> {
    let action = match action {
        Some(a) => a,
        None => {
            return execute_worker_list();
        }
    };

    match action {
        WorkerAction::Enable {
            remote_root,
            ssh_port,
            runtime,
        } => {
            let port = ssh_port.unwrap_or_else(detect_local_sshd_port);
            OutputHandler::print_info(&format!(
                "Checking local SSH server on port {}...",
                port
            ));
            let banner = check_local_sshd(port).map_err(|e| e.to_string())?;
            OutputHandler::print_info("Checking container runtime (docker/podman)...");
            let detected_rt =
                detect_local_container_runtime(runtime.as_deref()).map_err(|e| e.to_string())?;

            let host_cfg_path = worker_host_config_path().map_err(|e| e.to_string())?;
            let host_cfg = WorkerHostConfig {
                enabled: true,
                enabled_at: Some(get_iso_timestamp()),
                allowed_root: remote_root.clone(),
                ssh_port: port,
                container_runtime: Some(detected_rt.clone()),
            };
            save_worker_host_config(&host_cfg_path, &host_cfg).map_err(|e| e.to_string())?;

            let user = current_username();
            let lan_ip = ws_core::network::get_lan_ip(None);
            let port_flag = if port == 22 {
                String::new()
            } else {
                format!(" -p {}", port)
            };

            OutputHandler::print_success(&format!(
                "Worker mode enabled (SSH: {}, container runtime: {}).",
                banner, detected_rt
            ));
            OutputHandler::print_info(&format!(
                "Allowed root: {} (saved to {})",
                remote_root,
                host_cfg_path.display()
            ));
            println!(
                "  From a client machine, register this worker with:\n  ws worker add <name> {} -u {}{}",
                lan_ip, user, port_flag
            );
            Ok(())
        }
        WorkerAction::Disable => {
            let host_cfg_path = worker_host_config_path().map_err(|e| e.to_string())?;
            let mut host_cfg =
                load_worker_host_config(&host_cfg_path).map_err(|e| e.to_string())?;
            host_cfg.enabled = false;
            save_worker_host_config(&host_cfg_path, &host_cfg).map_err(|e| e.to_string())?;
            OutputHandler::print_success(
                "Worker mode disabled on this machine. Remote ws clients will no longer be accepted.",
            );
            Ok(())
        }
        WorkerAction::Add {
            name,
            host,
            user,
            port,
            identity,
            remote_root,
            ws_bin,
            default,
            yes,
            no_warm,
        } => execute_worker_add_interactive(
            manager,
            &name,
            &host,
            user,
            port,
            identity,
            remote_root,
            ws_bin,
            default,
            yes,
            no_warm,
        ),
        WorkerAction::List => execute_worker_list(),
        WorkerAction::Remove { name } => {
            let removed = remove_worker(&name).map_err(|e| e.to_string())?;
            if removed {
                OutputHandler::print_success(&format!("Removed worker '{}'.", name));
                Ok(())
            } else {
                Err(format!("Worker '{}' not found.", name))
            }
        }
        WorkerAction::Status { name } => execute_worker_status(manager, name.as_deref()),
        WorkerAction::Bootstrap { name } => {
            let orch = WorkerOrchestrator::from_project(
                &manager.config.project_root,
                name.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            OutputHandler::print_info(&format!(
                "Bootstrapping project '{}' onto worker '{}'...",
                orch.resolved.project_name, orch.resolved.name
            ));
            let report = run_async(orch.bootstrap_project(manager))?;
            OutputHandler::print_success(&format!(
                "Bootstrapped '{}' at {} ({} files synced in {}ms).",
                orch.resolved.project_name,
                report.remote_project_dir,
                report.stats.uploaded_files,
                report.elapsed_ms
            ));
            Ok(())
        }
        WorkerAction::Sync {
            name,
            repos,
            worker,
            remote: _,
            git,
        } => {
            let (ws_name, _, resolved_repos) =
                resolve_ws_and_repo_args(manager, name.as_deref(), None, Some(&repos), true, false)?;
            let orch = WorkerOrchestrator::from_project(
                &manager.config.project_root,
                worker.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            let filter = if resolved_repos.is_empty() {
                None
            } else {
                Some(resolved_repos)
            };
            let (_, stats, elapsed_ms) = run_async(orch.sync_workspace(
                manager,
                &ws_name,
                filter.as_deref(),
                git,
            ))?;
            OutputHandler::print_success(&format_sync_summary(
                &orch.resolved.name,
                &stats,
                elapsed_ms,
            ));
            Ok(())
        }
        WorkerAction::Pull {
            args,
            worker,
            remote: _,
        } => {
            let mut ws_arg: Option<String> = None;
            let mut repo_arg: Option<String> = None;
            let mut paths: Vec<String> = Vec::new();
            for token in args {
                if token.starts_with('@') && ws_arg.is_none() && paths.is_empty() {
                    ws_arg = Some(token);
                } else if token.starts_with('%') && repo_arg.is_none() && paths.is_empty() {
                    repo_arg = Some(parse_repo_token(manager, &token)?);
                } else {
                    paths.push(token);
                }
            }
            if paths.is_empty() {
                return Err(
                    "Specify at least one relative path to pull from the worker (e.g. 'ws worker pull @feat %repo target/release/app')."
                        .to_string(),
                );
            }
            let (ws_name, detected_repo, _) = resolve_ws_and_repo_args(
                manager,
                ws_arg.as_deref(),
                None,
                None,
                true,
                false,
            )?;
            let target_repo = repo_arg.or(detected_repo);
            let orch = WorkerOrchestrator::from_project(
                &manager.config.project_root,
                worker.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            let (count, bytes, missing) = run_async(orch.pull_artifacts(
                manager,
                &ws_name,
                target_repo.as_deref(),
                &paths,
            ))?;
            if !missing.is_empty() {
                OutputHandler::print_warning(&format!(
                    "Paths not found on worker '{}': {}",
                    orch.resolved.name,
                    missing.join(", ")
                ));
            }
            OutputHandler::print_success(&format!(
                "Pulled {} file(s) ({:.1} KB) from '{}'.",
                count,
                (bytes as f64) / 1024.0,
                orch.resolved.name
            ));
            Ok(())
        }
        WorkerAction::Watch {
            name,
            worker,
            remote: _,
            daemon,
            stop,
        } => {
            let (ws_name, _, _) =
                resolve_ws_and_repo_args(manager, name.as_deref(), None, None, true, false)?;
            let orch = WorkerOrchestrator::from_project(
                &manager.config.project_root,
                worker.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            let (ws_dir, repo_dirs) =
                WorkerOrchestrator::workspace_repo_dirs(manager, &ws_name)
                    .map_err(|e| e.to_string())?;

            if stop {
                if stop_watch(&ws_dir, &orch.resolved.name) {
                    OutputHandler::print_success(&format!(
                        "Stopped background watcher for '@{}' -> '{}'.",
                        ws_name, orch.resolved.name
                    ));
                } else {
                    OutputHandler::print_info(&format!(
                        "No active watcher found for '@{}' -> '{}'.",
                        ws_name, orch.resolved.name
                    ));
                }
                return Ok(());
            }

            if daemon {
                let st = spawn_detached_watch(
                    &manager.config.project_root,
                    &ws_dir,
                    &ws_name,
                    &orch.resolved.name,
                )
                .map_err(|e| e.to_string())?;
                OutputHandler::print_success(&format!(
                    "Started background watcher (PID {}) for '@{}' -> '{}'.",
                    st.pid, ws_name, orch.resolved.name
                ));
                Ok(())
            } else {
                run_async(run_watch_loop(
                    &manager.config.project_root,
                    &ws_dir,
                    &ws_name,
                    &orch.resolved.name,
                    repo_dirs,
                    false,
                ))
            }
        }
        WorkerAction::Clean {
            name,
            worker,
            remote: _,
        } => {
            let (ws_name, _, _) =
                resolve_ws_and_repo_args(manager, name.as_deref(), None, None, true, false)?;
            let (_, ws_dir) = manager
                .get_workspace_info(&ws_name)
                .map_err(|e| e.to_string())?;
            let orch = WorkerOrchestrator::from_project(
                &manager.config.project_root,
                worker.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            stop_tunnel(&ws_dir, &orch.resolved.name);
            stop_watch(&ws_dir, &orch.resolved.name);
            run_async(orch.cleanup_remote_workspace(&ws_name))?;
            OutputHandler::print_success(&format!(
                "Cleaned remote workspace '@{}' on worker '{}'.",
                ws_name, orch.resolved.name
            ));
            Ok(())
        }
    }
}

fn execute_worker_list() -> Result<(), String> {
    let file = load_global_workers().map_err(|e| e.to_string())?;
    if file.workers.is_empty() {
        OutputHandler::print_info(
            "No remote workers configured. Add one with: ws worker add <name> <host>",
        );
        return Ok(());
    }
    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_header(vec!["Worker", "Host", "User", "Remote Root", "Default"]);
    let mut names: Vec<&String> = file.workers.keys().collect();
    names.sort();
    for name in names {
        let cfg = &file.workers[name];
        let is_default = if file.default_worker.as_deref() == Some(name.as_str()) {
            "*"
        } else {
            ""
        };
        table.add_row(vec![
            name.as_str(),
            cfg.host.as_str(),
            cfg.user.as_deref().unwrap_or("(ssh config)"),
            cfg.remote_root.as_str(),
            is_default,
        ]);
    }
    println!("{table}");
    Ok(())
}

fn execute_worker_status(manager: &WorkspaceManager, name: Option<&str>) -> Result<(), String> {
    let file = load_global_workers().map_err(|e| e.to_string())?;
    let targets: Vec<String> = if let Some(n) = name {
        vec![n.to_string()]
    } else if !file.workers.is_empty() {
        let mut keys: Vec<String> = file.workers.keys().cloned().collect();
        keys.sort();
        keys
    } else {
        return Err("No remote workers configured. Add one with: ws worker add <name> <host>".to_string());
    };

    let mut table = Table::new();
    table.load_preset(UTF8_FULL_CONDENSED);
    table.set_header(vec![
        "Worker",
        "Host",
        "Status",
        "Remote ws",
        "Runtime",
        "CPU / Load",
        "RAM Free",
        "Disk Free",
    ]);

    for w_name in targets {
        let orch = match WorkerOrchestrator::from_project(&manager.config.project_root, Some(&w_name)) {
            Ok(o) => o,
            Err(e) => {
                table.add_row(vec![w_name, "-".into(), format!("error: {}", e), "-".into(), "-".into(), "-".into(), "-".into(), "-".into()]);
                continue;
            }
        };
        match run_async(orch.status()) {
            Ok(st) => {
                let rt_display = if st.container_runtime.is_empty() {
                    "none".to_string()
                } else {
                    st.container_runtime
                };
                table.add_row(vec![
                    st.worker_name,
                    format!("{} ({})", st.host, st.hostname),
                    "online".to_string(),
                    st.ws_version,
                    rt_display,
                    format!("{}c ({})", st.cpus, st.load_avg),
                    format!("{} MB", st.mem_free_mb),
                    format!("{} GB", st.disk_free_gb),
                ]);
            }
            Err(e) => {
                table.add_row(vec![
                    w_name,
                    orch.resolved.config.host,
                    format!("offline: {}", e),
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                    "-".to_string(),
                ]);
            }
        }
    }
    println!("{table}");
    Ok(())
}

// ==================== Remote Command Delegation Helpers ====================

pub fn execute_remote_exec(
    manager: &WorkspaceManager,
    worker_name: Option<&str>,
    ws_name: &str,
    repos: Option<&[String]>,
    all: bool,
    no_sync: bool,
    pull_paths: &[String],
    command: &[String],
) -> Result<(), String> {
    let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_name)
        .map_err(|e| e.to_string())?;
    let (meta, _) = manager
        .get_workspace_info(ws_name)
        .map_err(|e| e.to_string())?;

    let target_repos: Vec<String> = if all || repos.map(|r| r.is_empty()).unwrap_or(true) {
        let mut names: Vec<String> = meta.repositories.keys().cloned().collect();
        names.sort();
        names
    } else {
        repos.unwrap_or(&[]).to_vec()
    };

    let exit_code = run_async(async {
        let session = orch.connect().await?;
        let (runtime, worker_os) = orch.query_worker_runtime_with_session(&session).await?;
        let remote_project_dir = if no_sync {
            orch.ensure_remote_workspace_with_session(&session, manager, ws_name, false)
                .await?
        } else {
            let (dir, stats, elapsed) = orch
                .sync_workspace_with_session(&session, manager, ws_name, repos, false)
                .await?;
            OutputHandler::print_info(&format_sync_summary(&orch.resolved.name, &stats, elapsed));
            dir
        };

        let mut last_nonzero = 0i32;
        for repo_name in &target_repos {
            let repo_state = match meta.repositories.get(repo_name) {
                Some(s) => s,
                None => continue,
            };
            let (cname, _spec) = orch
                .ensure_repo_container_with_session(
                    &session,
                    manager,
                    ws_name,
                    repo_name,
                    &runtime,
                    &worker_os,
                    &remote_project_dir,
                )
                .await?;
            let remote_repo_dir = format!(
                "{}/workspaces/{}/{}",
                remote_project_dir, ws_name, repo_state.path
            );
            if target_repos.len() > 1 {
                OutputHandler::print_info(&format!(
                    "[{} / %{}] Running in container '{}'...",
                    orch.resolved.name, repo_name, cname
                ));
            }
            let rc = orch
                .exec_in_repo_container_with_session(
                    &session,
                    &runtime,
                    &cname,
                    &remote_repo_dir,
                    ws_name,
                    repo_name,
                    command,
                    true,
                )
                .await?;
            if rc != 0 {
                last_nonzero = rc;
            }
        }

        if !pull_paths.is_empty() {
            let target_repo = if target_repos.len() == 1 {
                Some(target_repos[0].as_str())
            } else {
                None
            };
            let (count, bytes, missing) = orch
                .pull_artifacts_with_session(&session, manager, ws_name, target_repo, pull_paths)
                .await?;
            if !missing.is_empty() {
                OutputHandler::print_warning(&format!(
                    "Pull paths not found on '{}': {}",
                    orch.resolved.name,
                    missing.join(", ")
                ));
            }
            if count > 0 {
                OutputHandler::print_success(&format!(
                    "Pulled {} artifact file(s) ({:.1} KB) from '{}'.",
                    count,
                    (bytes as f64) / 1024.0,
                    orch.resolved.name
                ));
            }
        }

        session.close().await;
        Ok(last_nonzero)
    })?;

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

pub fn execute_remote_shell(
    manager: &WorkspaceManager,
    worker_name: Option<&str>,
    ws_name: &str,
    repo_name: Option<&str>,
    no_sync: bool,
) -> Result<(), String> {
    let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_name)
        .map_err(|e| e.to_string())?;
    let (meta, _) = manager
        .get_workspace_info(ws_name)
        .map_err(|e| e.to_string())?;

    let target_repo = match repo_name {
        Some(r) => r.to_string(),
        None => meta
            .repositories
            .keys()
            .next()
            .cloned()
            .ok_or_else(|| format!("Workspace '@{}' has no repositories.", ws_name))?,
    };
    let repo_state = meta.repositories.get(&target_repo).ok_or_else(|| {
        format!(
            "Repository '%{}' is not in workspace '@{}'.",
            target_repo, ws_name
        )
    })?;

    let exit_code = run_async(async {
        let session = orch.connect().await?;
        let (runtime, worker_os) = orch.query_worker_runtime_with_session(&session).await?;
        let remote_project_dir = if no_sync {
            orch.ensure_remote_workspace_with_session(&session, manager, ws_name, false)
                .await?
        } else {
            let (dir, stats, elapsed) = orch
                .sync_workspace_with_session(&session, manager, ws_name, None, false)
                .await?;
            OutputHandler::print_info(&format_sync_summary(&orch.resolved.name, &stats, elapsed));
            dir
        };
        let (cname, _) = orch
            .ensure_repo_container_with_session(
                &session,
                manager,
                ws_name,
                &target_repo,
                &runtime,
                &worker_os,
                &remote_project_dir,
            )
            .await?;
        let remote_workdir = if repo_name.is_some() {
            format!("{}/workspaces/{}/{}", remote_project_dir, ws_name, repo_state.path)
        } else {
            format!("{}/workspaces/{}", remote_project_dir, ws_name)
        };
        let rc = orch
            .shell_in_repo_container_with_session(
                &session,
                &runtime,
                &cname,
                &remote_workdir,
                ws_name,
                &target_repo,
            )
            .await?;
        session.close().await;
        Ok(rc)
    })?;

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

pub fn execute_remote_ws_passthrough(
    manager: &WorkspaceManager,
    worker_name: Option<&str>,
    ws_name: &str,
    ws_args: &[String],
    do_sync: bool,
    interactive_pty: bool,
) -> Result<(), String> {
    let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_name)
        .map_err(|e| e.to_string())?;

    let exit_code = run_async(async {
        let session = orch.connect().await?;
        let remote_project_dir = if do_sync {
            let (dir, stats, elapsed) = orch
                .sync_workspace_with_session(&session, manager, ws_name, None, false)
                .await?;
            OutputHandler::print_info(&format_sync_summary(&orch.resolved.name, &stats, elapsed));
            dir
        } else {
            orch.ensure_remote_workspace_with_session(&session, manager, ws_name, false)
                .await?
        };

        let cmd = orch.build_remote_ws_cmd(&remote_project_dir, ws_args);
        let rc = session.exec_streaming(&cmd, interactive_pty).await?;
        session.close().await;
        Ok(rc)
    })?;

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

pub fn execute_remote_start(
    manager: &WorkspaceManager,
    worker_name: Option<&str>,
    ws_name: &str,
    start_ws_args: &[String],
    detached: bool,
    no_sync: bool,
    attach_mode: Option<&str>,
) -> Result<(), String> {
    let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_name)
        .map_err(|e| e.to_string())?;

    let (remote_project_dir, tunnel_state) = run_async(orch.start_remote_services(
        manager,
        ws_name,
        start_ws_args,
        no_sync,
    ))?;

    if let Some(ref ts) = tunnel_state {
        OutputHandler::print_success(&format!(
            "Services started on '{}' with {} forwarded port(s) (tunnel PID {}):",
            orch.resolved.name,
            ts.forwards.len(),
            ts.pid
        ));
        for f in &ts.forwards {
            println!(
                "  • %{} ({}) -> http://127.0.0.1:{} (remote :{})",
                f.service, f.port_name, f.local_port, f.remote_port
            );
        }
    } else {
        OutputHandler::print_success(&format!(
            "Services started on worker '{}'.",
            orch.resolved.name
        ));
    }

    if !detached {
        let mut attach_args = vec!["attach".to_string(), format!("@{}", ws_name)];
        if let Some(m) = attach_mode {
            attach_args.push("--mode".to_string());
            attach_args.push(m.to_string());
        }
        let rc = run_async(async {
            let session = orch.connect().await?;
            let cmd = orch.build_remote_ws_cmd(&remote_project_dir, &attach_args);
            let rc = session.exec_streaming(&cmd, true).await?;
            session.close().await;
            Ok(rc)
        })?;
        if rc != 0 {
            std::process::exit(rc);
        }
    }
    Ok(())
}

pub fn execute_remote_stop(
    manager: &WorkspaceManager,
    worker_name: Option<&str>,
    ws_name: &str,
) -> Result<(), String> {
    let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_name)
        .map_err(|e| e.to_string())?;
    run_async(orch.stop_remote_services(manager, ws_name))?;
    OutputHandler::print_success(&format!(
        "Stopped remote services and port tunnels for '@{}' on '{}'.",
        ws_name, orch.resolved.name
    ));
    Ok(())
}

pub fn execute_remote_info(
    manager: &WorkspaceManager,
    worker_name: Option<&str>,
    ws_name: &str,
) -> Result<(), String> {
    let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_name)
        .map_err(|e| e.to_string())?;
    execute_remote_ws_passthrough(
        manager,
        worker_name,
        ws_name,
        &["info".to_string(), format!("@{}", ws_name)],
        false,
        false,
    )?;

    if let Ok((_, ws_dir)) = manager.get_workspace_info(ws_name) {
        if let Some(ts) = get_active_tunnel(&ws_dir, &orch.resolved.name) {
            println!();
            OutputHandler::print_info(&format!(
                "Active local port forwards (PID {}):",
                ts.pid
            ));
            for f in &ts.forwards {
                println!(
                    "  • %{} ({}) -> http://127.0.0.1:{} (remote :{})",
                    f.service, f.port_name, f.local_port, f.remote_port
                );
            }
        }
    }
    Ok(())
}

/// Best-effort cleanup of mirrored workspaces, tunnels, and watchers on `ws end`.
pub fn cleanup_workspace_workers_on_end(manager: &WorkspaceManager, ws_name: &str) {
    let ws_dir: PathBuf = match manager.get_workspace_info(ws_name) {
        Ok((_, dir)) => dir,
        Err(_) => return,
    };

    let active_tunnels = list_active_tunnels(&ws_dir);
    let active_watchers = list_active_watchers(&ws_dir);
    if !active_tunnels.is_empty() {
        stop_all_tunnels(&ws_dir);
    }
    if !active_watchers.is_empty() {
        stop_all_watchers(&ws_dir);
    }

    let state = load_workspace_workers_state(&ws_dir);
    for worker_name in state.workers.keys() {
        match WorkerOrchestrator::from_project(&manager.config.project_root, Some(worker_name)) {
            Ok(orch) => {
                OutputHandler::print_info(&format!(
                    "Cleaning up mirrored workspace '@{}' on worker '{}'...",
                    ws_name, worker_name
                ));
                if let Err(e) = run_async(orch.cleanup_remote_workspace(ws_name)) {
                    OutputHandler::print_warning(&format!(
                        "Could not clean up '@{}' on worker '{}' (run 'ws worker clean @{} -w {}' later): {}",
                        ws_name, worker_name, ws_name, worker_name, e
                    ));
                }
            }
            Err(_) => {}
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WarmupMode {
    None,
    ImagesOnly,
    Full,
}

struct DiscoveredProject {
    name: String,
    root: PathBuf,
    app_config: ws_core::models::AppConfig,
    active_workspaces: Vec<String>,
    repo_specs: Vec<(String, ResolvedContainerSpec)>,
    is_current: bool,
}

fn discover_warmable_projects(current_manager: &WorkspaceManager) -> Vec<DiscoveredProject> {
    let mut paths: Vec<PathBuf> = list_registered_projects(None, true);
    let current_root = current_manager
        .config
        .project_root
        .canonicalize()
        .unwrap_or_else(|_| current_manager.config.project_root.clone());

    if current_manager.config.config_file_path.is_some()
        && !paths
            .iter()
            .any(|p| p.canonicalize().unwrap_or_else(|_| p.clone()) == current_root)
    {
        paths.insert(0, current_root.clone());
    }

    let mut out = Vec::new();
    for root in paths {
        let cfg_file = root.join("ws-project.yml");
        if !cfg_file.is_file() {
            continue;
        }
        let app_config = match ws_core::ConfigLoader::load_config(Some(&cfg_file), None, true) {
            Ok(c) => c,
            Err(_) => continue,
        };
        if app_config.repositories.is_empty() {
            continue;
        }
        let canon = root.canonicalize().unwrap_or_else(|_| root.clone());
        let is_current = canon == current_root;
        let proj_name = root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ws-project")
            .to_string();

        let mut active_workspaces = Vec::new();
        if app_config.workspaces_dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&app_config.workspaces_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir()
                        && (p.join("workspace.yml").is_file() || p.join("workspace.yaml").is_file())
                    {
                        if let Some(ws_n) = p.file_name().and_then(|n| n.to_str()) {
                            active_workspaces.push(ws_n.to_string());
                        }
                    }
                }
            }
        }
        active_workspaces.sort();

        let mut repo_names: Vec<String> = app_config.repositories.keys().cloned().collect();
        repo_names.sort();
        let mut repo_specs = Vec::new();
        for r_name in repo_names {
            let repo_cfg = &app_config.repositories[&r_name];
            // Find an existing checkout directory for toolchain manifest auto-detection
            let sample_checkout = active_workspaces.iter().find_map(|ws_n| {
                let candidate = app_config.workspaces_dir.join(ws_n).join(&repo_cfg.checkout);
                if candidate.is_dir() {
                    Some(candidate)
                } else {
                    None
                }
            });
            if let Ok(spec) = resolve_container_spec(
                &root,
                app_config.container.as_ref(),
                repo_cfg.container.as_ref(),
                sample_checkout.as_deref(),
            ) {
                repo_specs.push((r_name, spec));
            }
        }

        out.push(DiscoveredProject {
            name: proj_name,
            root,
            app_config,
            active_workspaces,
            repo_specs,
            is_current,
        });
    }
    out
}

fn execute_worker_add_interactive(
    manager: &WorkspaceManager,
    name: &str,
    host: &str,
    user: Option<String>,
    port: Option<u16>,
    identity: Option<String>,
    remote_root: String,
    ws_bin: String,
    default: bool,
    yes: bool,
    no_warm: bool,
) -> Result<(), String> {
    validate_worker_name(name).map_err(|e| e.to_string())?;
    let mut cfg = WorkerConfig::new(host.to_string());
    cfg.user = user;
    cfg.port = port;
    cfg.identity_file = identity;
    cfg.remote_root = remote_root;
    cfg.ws_bin = ws_bin;

    OutputHandler::print_info(&format!(
        "Verifying SSH connection, worker opt-in, and container runtime for '{}' ({})...",
        name, host
    ));
    let report = run_async(WorkerOrchestrator::verify_config(
        name,
        &cfg,
        HostKeyPolicy::default(),
    ))?;

    if report.container_runtime.trim().is_empty() {
        return Err(format!(
            "Worker '{}' has no container runtime (docker/podman) enabled. Run 'ws worker enable' on the worker first.",
            name
        ));
    }

    OutputHandler::print_success(&format!(
        "Verified '{}' ({}, ws {}, runtime: {}, {}c).",
        name, report.hostname, report.ws_version, report.container_runtime, report.cpus
    ));

    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let theme = ColorfulTheme::default();
    let discovered = if no_warm {
        Vec::new()
    } else {
        discover_warmable_projects(manager)
    };

    let mut selected_indices: Vec<usize> = Vec::new();
    let mut warmup_mode = WarmupMode::None;

    if !no_warm && !discovered.is_empty() {
        if interactive && !yes {
            println!();
            let labels: Vec<String> = discovered
                .iter()
                .map(|p| {
                    let ws_summary = if p.active_workspaces.is_empty() {
                        "no active workspaces".to_string()
                    } else {
                        p.active_workspaces
                            .iter()
                            .map(|w| format!("@{}", w))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let cur = if p.is_current { " [current]" } else { "" };
                    format!("{}{} ({})", p.name, cur, ws_summary)
                })
                .collect();
            let defaults: Vec<bool> = discovered.iter().map(|p| p.is_current).collect();

            selected_indices = MultiSelect::with_theme(&theme)
                .with_prompt(format!("Projects to warm on '{}' (Space to toggle)", name))
                .items(&labels)
                .defaults(&defaults)
                .interact()
                .map_err(|e| format!("Prompt cancelled: {}", e))?;

            if !selected_indices.is_empty() {
                println!();
                let mode_choice = Select::with_theme(&theme)
                    .with_prompt("Warm-up mode")
                    .items(&[
                        "Images only  (pull/build images; bootstrap workspaces on first use)",
                        "Full warm-up (bootstrap projects, sync workspaces & start containers)",
                    ])
                    .default(0)
                    .interact()
                    .map_err(|e| format!("Prompt cancelled: {}", e))?;
                warmup_mode = if mode_choice == 0 {
                    WarmupMode::ImagesOnly
                } else {
                    WarmupMode::Full
                };
            }
        } else if yes {
            // Non-interactive --yes: warm images only for current project if present
            for (idx, p) in discovered.iter().enumerate() {
                if p.is_current {
                    selected_indices.push(idx);
                }
            }
            if !selected_indices.is_empty() {
                warmup_mode = WarmupMode::ImagesOnly;
            }
        }
    }

    // Print structured table summary of everything that will be created/downloaded
    println!();
    OutputHandler::print_info("Planned Worker Registration:");
    let mut reg_table = Table::new();
    reg_table
        .load_preset(UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic);
    reg_table.set_header(vec!["Worker", "Host", "Runtime", "Remote Root", "Default"]);
    reg_table.add_row(vec![
        name,
        cfg.host.as_str(),
        report.container_runtime.as_str(),
        cfg.remote_root.as_str(),
        if default { "yes" } else { "no" },
    ]);
    println!("{reg_table}");

    if warmup_mode != WarmupMode::None && !selected_indices.is_empty() {
        // Group repos by unique image tag for a clean summary table
        let mut image_rows: Vec<(ResolvedContainerSpec, Vec<String>)> = Vec::new();
        for &idx in &selected_indices {
            let proj = &discovered[idx];
            for (r_name, spec) in &proj.repo_specs {
                let repo_ref = format!("{}/%{}", proj.name, r_name);
                if let Some(existing) = image_rows
                    .iter_mut()
                    .find(|(s, _)| s.image_tag == spec.image_tag)
                {
                    existing.1.push(repo_ref);
                } else {
                    image_rows.push((spec.clone(), vec![repo_ref]));
                }
            }
        }

        if !image_rows.is_empty() {
            println!();
            OutputHandler::print_info("Checking image sizes on worker...");
            let probe_orch = WorkerOrchestrator::with_resolved(
                ws_core::worker::config::ResolvedWorker {
                    name: name.to_string(),
                    config: cfg.clone(),
                    project_name: String::new(),
                    sync: ws_core::worker::config::WorkerSyncConfig::default(),
                },
                HostKeyPolicy::default(),
            );
            let specs_to_probe: Vec<ResolvedContainerSpec> =
                image_rows.iter().map(|(s, _)| s.clone()).collect();
            let probed_sizes = run_async(async {
                let session = probe_orch.connect().await?;
                let mut results = Vec::with_capacity(specs_to_probe.len());
                for sp in &specs_to_probe {
                    let est = probe_orch
                        .probe_image_size_with_session(
                            &session,
                            &report.container_runtime,
                            &report.arch,
                            sp,
                        )
                        .await;
                    results.push(est);
                }
                session.close().await;
                Ok(results)
            })
            .unwrap_or_else(|_| {
                specs_to_probe
                    .iter()
                    .map(|sp| ws_core::worker::container::ImageSizeEstimate::Heuristic {
                        est_mb: ws_core::worker::container::estimate_base_image_mb(&sp.base_image)
                            + ws_core::worker::container::estimate_packages_mb(&sp.packages),
                    })
                    .collect()
            });

            println!();
            OutputHandler::print_info("Container Images to Pull / Build:");
            let mut img_table = Table::new();
            img_table
                .load_preset(UTF8_FULL_CONDENSED)
                .set_content_arrangement(ContentArrangement::Dynamic);
            img_table.set_header(vec![
                "Image Tag",
                "Base Image",
                "Est. Size",
                "Packages",
                "Source",
                "Repos",
            ]);
            let mut total_dl_mb: u64 = 0;
            for ((spec, repos), size_est) in image_rows.iter().zip(probed_sizes.iter()) {
                total_dl_mb += size_est.estimated_download_mb();
                let pkgs = if spec.packages.is_empty() {
                    "-".to_string()
                } else {
                    spec.packages.join(", ")
                };
                img_table.add_row(vec![
                    spec.image_tag.clone(),
                    spec.base_image.clone(),
                    size_est.display(),
                    pkgs,
                    spec.source.clone(),
                    repos.join(", "),
                ]);
            }
            println!("{img_table}");
            if total_dl_mb == 0 {
                println!("  Total estimated download: 0 MB (all images already cached on worker)");
            } else {
                println!(
                    "  Total estimated download: ~{} MB across {} image(s)",
                    total_dl_mb,
                    image_rows.len()
                );
            }
        }

        if warmup_mode == WarmupMode::Full {
            println!();
            OutputHandler::print_info("Projects & Warm Containers to Create:");
            let mut full_table = Table::new();
            full_table
                .load_preset(UTF8_FULL_CONDENSED)
                .set_content_arrangement(ContentArrangement::Dynamic);
            full_table.set_header(vec!["Project", "Workspaces", "Containers"]);
            for &idx in &selected_indices {
                let proj = &discovered[idx];
                let ws_list = if proj.active_workspaces.is_empty() {
                    "-".to_string()
                } else {
                    proj.active_workspaces
                        .iter()
                        .map(|w| format!("@{}", w))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let mut cnames = Vec::new();
                for ws_n in &proj.active_workspaces {
                    for (r_name, spec) in &proj.repo_specs {
                        let cname = container_name(
                            &proj.name,
                            ws_n,
                            if spec.workspace_scoped {
                                None
                            } else {
                                Some(r_name.as_str())
                            },
                        );
                        if !cnames.contains(&cname) {
                            cnames.push(cname);
                        }
                    }
                }
                let c_list = if cnames.is_empty() {
                    "-".to_string()
                } else {
                    cnames.join(", ")
                };
                full_table.add_row(vec![proj.name.clone(), ws_list, c_list]);
            }
            println!("{full_table}");
        }
    }

    println!();

    if interactive && !yes {
        let proceed = Confirm::with_theme(&theme)
            .with_prompt("Proceed?")
            .default(true)
            .interact()
            .map_err(|e| format!("Prompt cancelled: {}", e))?;
        if !proceed {
            println!();
            OutputHandler::print_info("Cancelled. Worker was not registered.");
            return Ok(());
        }
        println!();
    }

    // Persist worker immediately now that SSH + opt-in + runtime are verified and user confirmed
    let path = add_worker(name, cfg, default).map_err(|e| e.to_string())?;
    OutputHandler::print_success(&format!(
        "Registered worker '{}' ({}, ws {}, runtime: {}, {}c) in {}",
        name,
        report.hostname,
        report.ws_version,
        report.container_runtime,
        report.cpus,
        path.display()
    ));

    if warmup_mode == WarmupMode::None || selected_indices.is_empty() {
        return Ok(());
    }

    // Execute warm-up steps (warn on partial failures without losing registration)
    let mut warmed_images: HashSet<String> = HashSet::new();
    for &idx in &selected_indices {
        let proj = &discovered[idx];
        let proj_mgr = WorkspaceManager::new(proj.app_config.clone(), None);
        let orch = match WorkerOrchestrator::from_project(&proj.root, Some(name)) {
            Ok(o) => o,
            Err(e) => {
                println!();
                OutputHandler::print_warning(&format!(
                    "Skipping warm-up for '{}': {}",
                    proj.name, e
                ));
                continue;
            }
        };

        let warm_res = run_async(async {
            let session = orch.connect().await?;
            let (runtime, worker_os) = orch.query_worker_runtime_with_session(&session).await?;

            // Build/pull each unique container image
            for (r_name, spec) in &proj.repo_specs {
                if !warmed_images.insert(spec.image_tag.clone()) {
                    continue;
                }
                println!();
                OutputHandler::print_info(&format!(
                    "Warming image {} ({}) for {}/%{} on '{}'...",
                    spec.image_tag, spec.base_image, proj.name, r_name, name
                ));
                orch.warm_image_with_session(&session, &runtime, spec)
                    .await?;
            }

            if warmup_mode == WarmupMode::Full {
                for ws_n in &proj.active_workspaces {
                    println!();
                    OutputHandler::print_info(&format!(
                        "Syncing {}/@{} and starting warm container(s) on '{}'...",
                        proj.name, ws_n, name
                    ));
                    let (remote_project_dir, _, _) = orch
                        .sync_workspace_with_session(&session, &proj_mgr, ws_n, None, false)
                        .await?;
                    if let Ok((meta, _)) = proj_mgr.get_workspace_info(ws_n) {
                        for r_name in meta.repositories.keys() {
                            let _ = orch
                                .ensure_repo_container_with_session(
                                    &session,
                                    &proj_mgr,
                                    ws_n,
                                    r_name,
                                    &runtime,
                                    &worker_os,
                                    &remote_project_dir,
                                )
                                .await?;
                        }
                    }
                }
            }

            session.close().await;
            Ok(())
        });

        println!();
        if let Err(e) = warm_res {
            OutputHandler::print_warning(&format!(
                "Warm-up for '{}' encountered an error (worker '{}' remains registered): {}",
                proj.name, name, e
            ));
        } else {
            OutputHandler::print_success(&format!(
                "Warmed '{}' on worker '{}'.",
                proj.name, name
            ));
        }
    }

    Ok(())
}
