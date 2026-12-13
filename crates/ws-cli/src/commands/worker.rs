use std::path::PathBuf;

use comfy_table::{presets::UTF8_FULL_CONDENSED, Table};
use ws_core::output::OutputHandler;
use ws_core::utils::get_iso_timestamp;
use ws_core::worker::agent::run_stdio_agent;
use ws_core::worker::config::{
    add_worker, check_local_sshd, detect_local_sshd_port, load_global_workers,
    load_worker_host_config, remove_worker, save_worker_host_config, validate_worker_name,
    worker_host_config_path, WorkerConfig, WorkerHostConfig,
};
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
        } => {
            let port = ssh_port.unwrap_or_else(detect_local_sshd_port);
            OutputHandler::print_info(&format!(
                "Checking local SSH server on port {}...",
                port
            ));
            let banner = check_local_sshd(port).map_err(|e| e.to_string())?;
            let host_cfg_path = worker_host_config_path().map_err(|e| e.to_string())?;
            let host_cfg = WorkerHostConfig {
                enabled: true,
                enabled_at: Some(get_iso_timestamp()),
                allowed_root: remote_root.clone(),
                ssh_port: port,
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
                "Worker mode enabled on this machine (SSH server verified: {}).",
                banner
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
        } => {
            validate_worker_name(&name).map_err(|e| e.to_string())?;
            let mut cfg = WorkerConfig::new(host.clone());
            cfg.user = user;
            cfg.port = port;
            cfg.identity_file = identity;
            cfg.remote_root = remote_root;
            cfg.ws_bin = ws_bin;

            OutputHandler::print_info(&format!(
                "Verifying SSH connection and worker opt-in for '{}' ({})...",
                name, host
            ));
            let report = run_async(WorkerOrchestrator::verify_config(
                &name,
                &cfg,
                HostKeyPolicy::default(),
            ))?;

            let path = add_worker(&name, cfg, default).map_err(|e| e.to_string())?;
            OutputHandler::print_success(&format!(
                "Registered worker '{}' ({}, ws {}, {}c) in {}",
                name,
                report.hostname,
                report.ws_version,
                report.cpus,
                path.display()
            ));
            Ok(())
        }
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
        "CPU / Load",
        "RAM Free",
        "Disk Free",
    ]);

    for w_name in targets {
        let orch = match WorkerOrchestrator::from_project(&manager.config.project_root, Some(&w_name)) {
            Ok(o) => o,
            Err(e) => {
                table.add_row(vec![w_name, "-".into(), format!("error: {}", e), "-".into(), "-".into(), "-".into(), "-".into()]);
                continue;
            }
        };
        match run_async(orch.status()) {
            Ok(st) => {
                table.add_row(vec![
                    st.worker_name,
                    format!("{} ({})", st.host, st.hostname),
                    "online".to_string(),
                    st.ws_version,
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

    let exit_code = run_async(async {
        let session = orch.connect().await?;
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

        let mut ws_args = vec!["exec".to_string(), format!("@{}", ws_name)];
        if all {
            ws_args.push("--all".to_string());
        } else if let Some(r_list) = repos {
            for r in r_list {
                ws_args.push(format!("%{}", r));
            }
        }
        ws_args.push("--".to_string());
        ws_args.extend(command.iter().cloned());

        let cmd = orch.build_remote_ws_cmd(&remote_project_dir, &ws_args);
        let rc = session.exec_streaming(&cmd, true).await?;

        if !pull_paths.is_empty() {
            let target_repo = repos.and_then(|r| if r.len() == 1 { Some(r[0].as_str()) } else { None });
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
