use std::collections::HashSet;
use std::io::IsTerminal;
use std::path::PathBuf;

use comfy_table::{presets::UTF8_FULL_CONDENSED, ContentArrangement, Table};
use dialoguer::{theme::ColorfulTheme, Confirm, MultiSelect, Select};
use ws_core::output::OutputHandler;
use ws_core::registry::list_registered_projects;
use ws_core::toolchain::{
    analyze_failure, collect_repo_commands, format_failure_hints, resolve_toolchain_spec,
    ResolvedToolchainSpec,
};
use ws_core::utils::get_iso_timestamp;
use ws_core::worker::agent::run_stdio_agent;
use ws_core::worker::config::{
    add_worker, check_local_sshd, check_passwordless_sudo, detect_local_container_runtime,
    detect_local_mise, detect_local_pkg_manager, detect_local_sshd_port, install_local_mise,
    load_global_workers, load_worker_host_config, remove_worker, save_worker_host_config,
    set_default_worker, set_project_default_worker, validate_worker_name, worker_host_config_path,
    WorkerConfig,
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

use crate::cli::{WorkerAction, WorkerDaemonAction, WorkerServiceAction};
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
            bind,
            lan_ip,
        } => {
            let specs: Vec<PortForwardSpec> = serde_json::from_str(&forwards)
                .map_err(|e| format!("Invalid forwards JSON: {}", e))?;
            run_async(run_tunnel_daemon(
                &project,
                &workspace_dir,
                &workspace,
                &worker,
                specs,
                &bind,
                lan_ip,
            ))
        }
        WorkerDaemonAction::Watch {
            project,
            workspace_dir,
            workspace,
            worker,
            skip_initial_sync,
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
                skip_initial_sync,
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
            allow_sys_packages,
        } => {
            let port = ssh_port.unwrap_or_else(detect_local_sshd_port);
            OutputHandler::print_info(&format!(
                "Checking local SSH server on port {}...",
                port
            ));
            let banner = check_local_sshd(port).map_err(|e| e.to_string())?;

            OutputHandler::print_info("Checking mise toolchain manager...");
            let mise_bin = match detect_local_mise() {
                Some(bin) => bin,
                None => {
                    OutputHandler::print_info(
                        "mise not found; installing to ~/.local/bin/mise (no root required)...",
                    );
                    install_local_mise().map_err(|e| e.to_string())?
                }
            };

            let pkg_manager = detect_local_pkg_manager();
            if allow_sys_packages && !check_passwordless_sudo() {
                OutputHandler::print_warning(
                    "--allow-sys-packages was enabled, but 'sudo -n true' did not succeed. \
                     Configure passwordless sudo for your package manager or remote OS installs will fail with a manual install command.",
                );
            }

            let detected_rt = match detect_local_container_runtime(runtime.as_deref()) {
                Ok(rt) => Some(rt),
                Err(_) => {
                    OutputHandler::print_warning(
                        "No container runtime (docker/podman) detected — backing services (postgres, redis, etc.) will not be available on this worker.",
                    );
                    None
                }
            };

            let host_cfg_path = worker_host_config_path().map_err(|e| e.to_string())?;
            let mut host_cfg =
                load_worker_host_config(&host_cfg_path).unwrap_or_default();
            host_cfg.enabled = true;
            host_cfg.enabled_at = Some(get_iso_timestamp());
            host_cfg.allowed_root = remote_root.clone();
            host_cfg.ssh_port = port;
            host_cfg.container_runtime = detected_rt.clone();
            host_cfg.mise_bin = Some(mise_bin.clone());
            host_cfg.allow_sys_packages = allow_sys_packages;
            host_cfg.pkg_manager = pkg_manager.clone();
            save_worker_host_config(&host_cfg_path, &host_cfg).map_err(|e| e.to_string())?;

            let user = current_username();
            let lan_ip = ws_core::network::get_lan_ip(None);
            let port_flag = if port == 22 {
                String::new()
            } else {
                format!(" -p {}", port)
            };

            OutputHandler::print_success(&format!(
                "Worker mode enabled (SSH: {}, mise: {}, pkg manager: {}, allow-sys-packages: {}, backing services: {}).",
                banner,
                mise_bin,
                pkg_manager.as_deref().unwrap_or("none"),
                if allow_sys_packages { "yes" } else { "no" },
                detected_rt.as_deref().unwrap_or("none"),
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
        WorkerAction::Default { name, project } => {
            if project {
                let path = set_project_default_worker(&manager.config.project_root, &name)
                    .map_err(|e| e.to_string())?;
                OutputHandler::print_success(&format!(
                    "Set project default worker to '{}' (saved to {}).",
                    name,
                    path.display()
                ));
            } else {
                let path = set_default_worker(&name).map_err(|e| e.to_string())?;
                OutputHandler::print_success(&format!(
                    "Set global default worker to '{}' (saved to {}).",
                    name,
                    path.display()
                ));
            }
            Ok(())
        }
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
        WorkerAction::Cp {
            src,
            dst,
            worker,
            recursive,
        } => execute_worker_cp(manager, &src, &dst, worker.as_deref(), recursive),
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
                    false,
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
        WorkerAction::Service(svc_args) => execute_worker_service_action(manager, svc_args.action),
    }
}

fn execute_worker_service_action(
    manager: &WorkspaceManager,
    action: Option<WorkerServiceAction>,
) -> Result<(), String> {
    use ws_core::models::InfraServiceConfig;
    use ws_core::worker::services::{
        list_catalog_rows, local_worker_service_add, local_worker_service_list,
        local_worker_service_remove, local_worker_service_restart, local_worker_service_start,
        local_worker_service_stop, user_services_catalog_path, write_default_user_catalog,
    };
    use ws_core::worker::ssh::{shell_escape, REMOTE_PATH_EXPORT};

    let action = action.unwrap_or(WorkerServiceAction::List {
        worker: None,
        remote: false,
    });

    // Helper to forward a `ws worker service ...` command to a remote worker when -w/--remote is passed
    let forward_remote = |worker_opt: Option<&str>, args: Vec<String>| -> Result<(), String> {
        let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_opt)
            .map_err(|e| e.to_string())?;
        let rc = run_async(async {
            let session = orch.connect().await?;
            let escaped: Vec<String> = args.iter().map(|a| shell_escape(a)).collect();
            let cmd = format!(
                "{} && {} worker service {}",
                REMOTE_PATH_EXPORT,
                shell_escape(&orch.resolved.config.ws_bin),
                escaped.join(" ")
            );
            let rc = session.exec_streaming(&cmd, false).await?;
            session.close().await;
            Ok(rc)
        })?;
        if rc != 0 {
            std::process::exit(rc);
        }
        Ok(())
    };

    match action {
        WorkerServiceAction::Add {
            name,
            preset,
            version,
            image,
            port,
            publish,
            env,
            external,
            no_start,
            worker,
            remote,
        } => {
            if let Some(worker_opt) = resolve_worker_flag(worker.as_deref(), remote) {
                let mut fwd = vec!["add".to_string(), name];
                if let Some(p) = preset {
                    fwd.push("--preset".to_string());
                    fwd.push(p);
                }
                if let Some(v) = version {
                    fwd.push("--version".to_string());
                    fwd.push(v);
                }
                if let Some(i) = image {
                    fwd.push("--image".to_string());
                    fwd.push(i);
                }
                if let Some(p) = port {
                    fwd.push("--port".to_string());
                    fwd.push(p.to_string());
                }
                for pm in publish {
                    fwd.push("--publish".to_string());
                    fwd.push(pm);
                }
                for kv in env {
                    fwd.push("--env".to_string());
                    fwd.push(kv);
                }
                if let Some(ext) = external {
                    fwd.push("--external".to_string());
                    fwd.push(ext);
                }
                if no_start {
                    fwd.push("--no-start".to_string());
                }
                return forward_remote(worker_opt, fwd);
            }

            let mut env_map = std::collections::HashMap::new();
            for kv in env {
                if let Some((k, v)) = kv.split_once('=') {
                    env_map.insert(k.to_string(), v.to_string());
                } else {
                    return Err(format!("Invalid --env '{}': expected KEY=VALUE.", kv));
                }
            }
            let cfg = InfraServiceConfig {
                preset,
                version,
                image,
                scope: Some("worker".to_string()),
                port,
                ports: publish,
                env: env_map,
                external_url: external,
                ..Default::default()
            };
            let ep = local_worker_service_add(&name, cfg, !no_start).map_err(|e| e.to_string())?;
            OutputHandler::print_success(&format!(
                "Worker service '{}' ready at {} ({}).",
                name, ep.url, ep.scope
            ));
            Ok(())
        }
        WorkerServiceAction::List { worker, remote } => {
            if let Some(worker_opt) = resolve_worker_flag(worker.as_deref(), remote) {
                return forward_remote(worker_opt, vec!["list".to_string()]);
            }
            let rows = local_worker_service_list().map_err(|e| e.to_string())?;
            if rows.is_empty() {
                OutputHandler::print_info(
                    "No worker-wide services configured. Add one with: ws worker service add postgres",
                );
                return Ok(());
            }
            let mut table = Table::new();
            table
                .load_preset(UTF8_FULL_CONDENSED)
                .set_content_arrangement(ContentArrangement::Dynamic);
            table.set_header(vec!["Service", "Image / Endpoint", "Status", "Port", "Container"]);
            for r in rows {
                table.add_row(vec![r.name, r.image_or_url, r.status, r.port, r.container]);
            }
            println!("{table}");
            Ok(())
        }
        WorkerServiceAction::Start {
            name,
            worker,
            remote,
        } => {
            if let Some(worker_opt) = resolve_worker_flag(worker.as_deref(), remote) {
                return forward_remote(worker_opt, vec!["start".to_string(), name]);
            }
            let ep = local_worker_service_start(&name).map_err(|e| e.to_string())?;
            OutputHandler::print_success(&format!(
                "Started worker service '{}' at {}.",
                name, ep.url
            ));
            Ok(())
        }
        WorkerServiceAction::Stop {
            name,
            worker,
            remote,
        } => {
            if let Some(worker_opt) = resolve_worker_flag(worker.as_deref(), remote) {
                return forward_remote(worker_opt, vec!["stop".to_string(), name]);
            }
            local_worker_service_stop(&name).map_err(|e| e.to_string())?;
            OutputHandler::print_success(&format!("Stopped worker service '{}'.", name));
            Ok(())
        }
        WorkerServiceAction::Restart {
            name,
            worker,
            remote,
        } => {
            if let Some(worker_opt) = resolve_worker_flag(worker.as_deref(), remote) {
                return forward_remote(worker_opt, vec!["restart".to_string(), name]);
            }
            let ep = local_worker_service_restart(&name).map_err(|e| e.to_string())?;
            OutputHandler::print_success(&format!(
                "Restarted worker service '{}' at {}.",
                name, ep.url
            ));
            Ok(())
        }
        WorkerServiceAction::Remove {
            name,
            worker,
            remote,
        } => {
            if let Some(worker_opt) = resolve_worker_flag(worker.as_deref(), remote) {
                return forward_remote(worker_opt, vec!["remove".to_string(), name]);
            }
            if local_worker_service_remove(&name).map_err(|e| e.to_string())? {
                OutputHandler::print_success(&format!("Removed worker service '{}'.", name));
                Ok(())
            } else {
                Err(format!("Worker service '{}' not found.", name))
            }
        }
        WorkerServiceAction::Sync { worker, remote: _ } => {
            let local_services: std::collections::BTreeMap<String, InfraServiceConfig> =
                worker_host_config_path()
                    .ok()
                    .and_then(|p| load_worker_host_config(&p).ok())
                    .map(|h| h.services.into_iter().collect())
                    .unwrap_or_default();
            if local_services.is_empty() {
                OutputHandler::print_info(
                    "No local backing services configured to sync. Add one with: ws worker service add <name>",
                );
                return Ok(());
            }
            let orch = WorkerOrchestrator::from_project(
                &manager.config.project_root,
                worker.as_deref(),
            )
            .map_err(|e| e.to_string())?;
            OutputHandler::print_info(&format!(
                "Syncing {} local backing service(s) to worker '{}'...",
                local_services.len(),
                orch.resolved.name
            ));
            let (succeeded, failed) =
                mirror_local_services_to_worker(&orch, &local_services)?;
            if failed == 0 {
                OutputHandler::print_success(&format!(
                    "Synced {} backing service(s) to worker '{}'.",
                    succeeded, orch.resolved.name
                ));
                Ok(())
            } else {
                Err(format!(
                    "Synced {} service(s) to '{}', but {} failed.",
                    succeeded, orch.resolved.name, failed
                ))
            }
        }
        WorkerServiceAction::Catalog { init, force } => {
            if init {
                let path = write_default_user_catalog(force).map_err(|e| e.to_string())?;
                OutputHandler::print_success(&format!(
                    "Initialized declarative service catalog at '{}'.",
                    path.display()
                ));
                OutputHandler::print_info(
                    "Edit this file to override built-in Docker services or define new ones, then run 'ws worker service restart <name>'.",
                );
                return Ok(());
            }
            let rows = list_catalog_rows(Some(&manager.config.project_root));
            let mut table = Table::new();
            table
                .load_preset(UTF8_FULL_CONDENSED)
                .set_content_arrangement(ContentArrangement::Dynamic);
            table.set_header(vec!["Service", "Source", "Image", "Ports"]);
            for r in rows {
                table.add_row(vec![r.name, r.source, r.image, r.ports]);
            }
            println!("{table}");
            if let Ok(p) = user_services_catalog_path() {
                OutputHandler::print_info(&format!(
                    "User catalog path: {} (run 'ws worker service catalog --init' to create/edit)",
                    p.display()
                ));
            }
            Ok(())
        }
    }
}

fn mirror_local_services_to_worker(
    orch: &WorkerOrchestrator,
    local_services: &std::collections::BTreeMap<String, ws_core::models::InfraServiceConfig>,
) -> Result<(usize, usize), String> {
    let worker_name = orch.resolved.name.clone();
    run_async(async {
        let session = orch.connect().await?;
        let mut succeeded = 0usize;
        let mut failed = 0usize;
        for (svc_name, svc_cfg) in local_services {
            println!();
            OutputHandler::print_info(&format!(
                "Mirroring backing service '{}' onto '{}'...",
                svc_name, worker_name
            ));
            let mut args = vec!["add".to_string(), svc_name.clone()];
            if let Some(ref p) = svc_cfg.preset {
                args.push("--preset".to_string());
                args.push(p.clone());
            }
            if let Some(ref v) = svc_cfg.version {
                args.push("--version".to_string());
                args.push(v.clone());
            }
            if let Some(ref img) = svc_cfg.image {
                args.push("--image".to_string());
                args.push(img.clone());
            }
            if let Some(port) = svc_cfg.port {
                args.push("--port".to_string());
                args.push(port.to_string());
            }
            for pm in &svc_cfg.ports {
                args.push("--publish".to_string());
                args.push(pm.clone());
            }
            let mut env_keys: Vec<&String> = svc_cfg.env.keys().collect();
            env_keys.sort();
            for k in env_keys {
                if let Some(v) = svc_cfg.env.get(k) {
                    args.push("--env".to_string());
                    args.push(format!("{}={}", k, v));
                }
            }
            if let Some(ref ext) = svc_cfg.external_url {
                args.push("--external".to_string());
                args.push(ext.clone());
            }
            let escaped: Vec<String> = args
                .iter()
                .map(|a| ws_core::worker::ssh::shell_escape(a))
                .collect();
            let cmd = format!(
                "{} && {} worker service {}",
                ws_core::worker::ssh::REMOTE_PATH_EXPORT,
                ws_core::worker::ssh::shell_escape(&orch.resolved.config.ws_bin),
                escaped.join(" ")
            );
            match session.exec_streaming(&cmd, false).await {
                Ok(0) => succeeded += 1,
                Ok(rc) => {
                    failed += 1;
                    OutputHandler::print_warning(&format!(
                        "Failed to mirror service '{}' onto '{}' (exit {}). Continuing...",
                        svc_name, worker_name, rc
                    ));
                }
                Err(e) => {
                    failed += 1;
                    OutputHandler::print_warning(&format!(
                        "Failed to mirror service '{}' onto '{}': {}. Continuing...",
                        svc_name, worker_name, e
                    ));
                }
            }
        }
        session.close().await;
        Ok((succeeded, failed))
    })
}

fn parse_cp_endpoint(raw: &str, registered: &HashSet<String>) -> Option<(Option<String>, String)> {
    // `:path` uses default worker (or `-w <worker>`)
    if let Some(rest) = raw.strip_prefix(':') {
        return Some((None, rest.to_string()));
    }
    // `<worker>:<path>` if `<worker>` is a registered worker name and `raw` isn't a local path
    if let Some((prefix, rest)) = raw.split_once(':') {
        if !prefix.is_empty()
            && registered.contains(prefix)
            && !std::path::Path::new(raw).exists()
        {
            return Some((Some(prefix.to_string()), rest.to_string()));
        }
    }
    None
}

fn execute_worker_cp(
    manager: &WorkspaceManager,
    src: &str,
    dst: &str,
    worker_override: Option<&str>,
    recursive: bool,
) -> Result<(), String> {
    let global = load_global_workers().map_err(|e| e.to_string())?;
    let registered: HashSet<String> = global.workers.keys().cloned().collect();

    let src_remote = parse_cp_endpoint(src, &registered);
    let dst_remote = parse_cp_endpoint(dst, &registered);

    let (is_pull, worker_opt, remote_path, local_path) = match (src_remote, dst_remote) {
        (Some((w, rpath)), None) => (true, w.or_else(|| worker_override.map(String::from)), rpath, dst.to_string()),
        (None, Some((w, rpath))) => (false, w.or_else(|| worker_override.map(String::from)), rpath, src.to_string()),
        (Some(_), Some(_)) => {
            return Err("Both source and destination are remote. Specify one local path and one remote '<worker>:<path>' or ':<path>'.".to_string());
        }
        (None, None) => {
            return Err("Neither source nor destination specifies a worker. Prefix the remote path with '<worker>:' or ':' (for default worker), e.g.: ws worker cp :~/file.txt ./file.txt".to_string());
        }
    };

    let orch = WorkerOrchestrator::from_project(
        &manager.config.project_root,
        worker_opt.as_deref(),
    )
    .map_err(|e| e.to_string())?;
    let target = ws_core::worker::ssh_config::resolve_ssh_target(&orch.resolved.config)
        .map_err(|e| e.to_string())?;

    let mut scp = std::process::Command::new("scp");
    if recursive || (!is_pull && std::path::Path::new(&local_path).is_dir()) {
        scp.arg("-r");
    }
    if target.port != 22 {
        scp.arg("-P").arg(target.port.to_string());
    }
    if let Some(id) = target.identity_files.iter().find(|p| p.is_file()) {
        scp.arg("-i").arg(id);
    }
    if !target.proxy_jump.is_empty() {
        let hops: Vec<String> = target
            .proxy_jump
            .iter()
            .map(|h| {
                if h.port != 22 {
                    format!("{}@{}:{}", h.user, h.hostname, h.port)
                } else {
                    format!("{}@{}", h.user, h.hostname)
                }
            })
            .collect();
        scp.arg("-J").arg(hops.join(","));
    }

    let remote_spec = format!("{}@{}:{}", target.user, target.hostname, remote_path);
    if is_pull {
        OutputHandler::print_info(&format!(
            "Copying {}:{} -> {}...",
            orch.resolved.name, remote_path, local_path
        ));
        scp.arg(&remote_spec).arg(&local_path);
    } else {
        OutputHandler::print_info(&format!(
            "Copying {} -> {}:{}...",
            local_path, orch.resolved.name, remote_path
        ));
        scp.arg(&local_path).arg(&remote_spec);
    }

    let status = scp
        .status()
        .map_err(|e| format!("Failed to execute 'scp' (is OpenSSH client installed?): {}", e))?;
    if !status.success() {
        return Err(format!("scp exited with status {}", status));
    }
    Ok(())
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
        let caps = orch.query_worker_capabilities_with_session(&session).await?;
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

        let infra = if !caps.container_runtime.is_empty() {
            orch.ensure_workspace_services_with_session(
                &session,
                manager,
                ws_name,
                &caps.container_runtime,
                &remote_project_dir,
            )
            .await?
        } else {
            ws_core::worker::services::InfraRegistry::default()
        };

        let tc_registry = orch
            .ensure_workspace_toolchains_with_session(
                &session,
                manager,
                ws_name,
                &caps,
                &remote_project_dir,
            )
            .await?;

        let pkg_mgr_opt = if caps.pkg_manager.is_empty() {
            None
        } else {
            Some(caps.pkg_manager.as_str())
        };

        let mut last_nonzero = 0i32;
        for repo_name in &target_repos {
            let repo_state = match meta.repositories.get(repo_name) {
                Some(s) => s,
                None => continue,
            };
            let remote_repo_dir = format!(
                "{}/workspaces/{}/{}",
                remote_project_dir, ws_name, repo_state.path
            );
            if target_repos.len() > 1 {
                OutputHandler::print_info(&format!(
                    "[{} / %{}] Running via mise...",
                    orch.resolved.name, repo_name
                ));
            }
            let rc = orch
                .exec_with_toolchain_with_session(
                    &session,
                    tc_registry.get(repo_name),
                    pkg_mgr_opt,
                    &remote_repo_dir,
                    ws_name,
                    repo_name,
                    &infra,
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
        let caps = orch.query_worker_capabilities_with_session(&session).await?;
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
        let infra = if !caps.container_runtime.is_empty() {
            orch.ensure_workspace_services_with_session(
                &session,
                manager,
                ws_name,
                &caps.container_runtime,
                &remote_project_dir,
            )
            .await?
        } else {
            ws_core::worker::services::InfraRegistry::default()
        };
        let tc_registry = orch
            .ensure_workspace_toolchains_with_session(
                &session,
                manager,
                ws_name,
                &caps,
                &remote_project_dir,
            )
            .await?;
        let remote_workdir = if repo_name.is_some() {
            format!("{}/workspaces/{}/{}", remote_project_dir, ws_name, repo_state.path)
        } else {
            format!("{}/workspaces/{}", remote_project_dir, ws_name)
        };
        let rc = orch
            .shell_with_toolchain_with_session(
                &session,
                tc_registry.get(&target_repo),
                &remote_workdir,
                ws_name,
                &target_repo,
                &infra,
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

fn build_remote_attach_env_prefix(
    worker_name: &str,
    tunnel: Option<&ws_core::worker::tunnel::TunnelState>,
) -> String {
    let mut parts = vec![format!(
        "export WS_REMOTE_WORKER={}",
        ws_core::worker::ssh::shell_escape(worker_name)
    )];
    if let Some(ts) = tunnel {
        let map_str = ts
            .forwards
            .iter()
            .map(|f| format!("{}:{}={}", f.service, f.remote_port, f.local_port))
            .collect::<Vec<_>>()
            .join(",");
        if !map_str.is_empty() {
            parts.push(format!(
                "export WS_REMOTE_PORT_MAP={}",
                ws_core::worker::ssh::shell_escape(&map_str)
            ));
        }
        if ts.bind_addr == "0.0.0.0" {
            if let Some(ref ip) = ts.lan_ip {
                parts.push(format!(
                    "export WS_REMOTE_LAN_IP={}",
                    ws_core::worker::ssh::shell_escape(ip)
                ));
            }
        }
    }
    format!("{}; ", parts.join("; "))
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

        let mut pkg_mgr_for_diag: Option<String> = None;
        if do_sync {
            if let Ok(caps) = orch.query_worker_capabilities_with_session(&session).await {
                if !caps.pkg_manager.is_empty() {
                    pkg_mgr_for_diag = Some(caps.pkg_manager.clone());
                }
                if !caps.container_runtime.is_empty() {
                    let _ = orch
                        .ensure_workspace_services_with_session(
                            &session,
                            manager,
                            ws_name,
                            &caps.container_runtime,
                            &remote_project_dir,
                        )
                        .await?;
                }
                let _ = orch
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

        let is_lifecycle_or_setup = matches!(
            ws_args.first().map(|s| s.as_str()),
            Some("lifecycle") | Some("setup")
        );
        let base_cmd = orch.build_remote_ws_cmd(&remote_project_dir, ws_args);
        let cmd = if ws_args.first().map(|s| s.as_str()) == Some("attach") {
            let tunnel = manager
                .get_workspace_info(ws_name)
                .ok()
                .and_then(|(_, ws_dir)| get_active_tunnel(&ws_dir, &orch.resolved.name));
            format!(
                "{}{}",
                build_remote_attach_env_prefix(&orch.resolved.name, tunnel.as_ref()),
                base_cmd
            )
        } else if is_lifecycle_or_setup {
            let mut prefix = "export WS_WORKER_EXEC=1; ".to_string();
            if manager.config.workspace.expose_lan {
                let ip = ws_core::network::get_lan_ip(None);
                prefix.push_str(&format!(
                    "export WS_LAN_IP={}; ",
                    ws_core::worker::ssh::shell_escape(&ip)
                ));
            }
            format!("{}{}", prefix, base_cmd)
        } else {
            base_cmd
        };
        let (rc, tail) = session
            .exec_streaming_with_tail(&cmd, interactive_pty)
            .await?;
        if rc != 0 {
            let hints = analyze_failure(&tail, pkg_mgr_for_diag.as_deref());
            if let Some(msg) = format_failure_hints(&hints) {
                OutputHandler::print_warning(&msg);
            }
            session.close().await;
            return Ok(rc);
        }

        // Run any `where: local` lifecycle hooks locally (pulling declared `pull:` artifacts first)
        if is_lifecycle_or_setup && !ws_args.iter().any(|a| a == "status" || a == "--dry-run") {
            let (meta, ws_dir) = manager.get_workspace_info(ws_name)?;
            let mut explicit_repos: Vec<String> = ws_args
                .iter()
                .filter_map(|a| a.strip_prefix('%').map(|s| s.to_string()))
                .collect();
            if explicit_repos.is_empty() {
                explicit_repos = meta.repositories.keys().cloned().collect();
                explicit_repos.sort();
            }
            let stages: Vec<String> = ws_args
                .iter()
                .filter(|a| a.starts_with('+'))
                .cloned()
                .collect();
            let stage_filter = if stages.is_empty() {
                None
            } else {
                Some(stages.as_slice())
            };

            let deferred = ws_core::lifecycle::collect_deferred_local_hooks(
                &manager.config,
                &explicit_repos,
                stage_filter,
            );
            if !deferred.is_empty() {
                let slot = ws_core::env::EnvEngine::get_workspace_slot(
                    &manager.config.workspaces_dir,
                    ws_name,
                );
                let lan_ip = ws_core::network::get_lan_ip(None);
                let mut local_rc = 0i32;

                for (repo_opt, stage_key, hook) in deferred {
                    let Some(ref raw_cmd) = hook.run else {
                        continue;
                    };
                    if !hook.pull.is_empty() {
                        OutputHandler::print_info(&format!(
                            "Pulling {} artifact path(s) from '{}' before local hook ({})...",
                            hook.pull.len(),
                            orch.resolved.name,
                            stage_key
                        ));
                        let (count, bytes, missing) = orch
                            .pull_artifacts_with_session(
                                &session,
                                manager,
                                ws_name,
                                repo_opt.as_deref(),
                                &hook.pull,
                            )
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
                                "Pulled {} file(s) ({:.1} KB) from '{}'.",
                                count,
                                (bytes as f64) / 1024.0,
                                orch.resolved.name
                            ));
                        }
                    }

                    let (work_dir, env_vars, expanded) = if let Some(ref r_name) = repo_opt {
                        let repo_state = match meta.repositories.get(r_name) {
                            Some(s) => s,
                            None => continue,
                        };
                        let wt_dir = ws_dir.join(&repo_state.path);
                        let env_vars = ws_core::env::EnvEngine::resolve_repo_env(
                            &manager.config,
                            ws_name,
                            r_name,
                            slot,
                            None,
                            Some(&lan_ip),
                            Some(&lan_ip),
                            None,
                        );
                        let exp = ws_core::env::EnvEngine::expand_command(
                            raw_cmd,
                            &env_vars,
                            ws_name,
                            r_name,
                            slot,
                            Some(&manager.config.project_root),
                            Some(&manager.config.workspaces_dir),
                            None,
                            Some(&lan_ip),
                            Some(&lan_ip),
                            None,
                        );
                        (wt_dir, env_vars, exp)
                    } else {
                        let env_vars = ws_core::env::EnvEngine::resolve_workspace_env(
                            &manager.config,
                            ws_name,
                            slot,
                            None,
                            Some(&lan_ip),
                            Some(&lan_ip),
                            None,
                        );
                        let exp = ws_core::env::EnvEngine::expand_command(
                            raw_cmd,
                            &env_vars,
                            ws_name,
                            ws_name,
                            slot,
                            Some(&manager.config.project_root),
                            Some(&manager.config.workspaces_dir),
                            None,
                            Some(&lan_ip),
                            Some(&lan_ip),
                            None,
                        );
                        (ws_dir.clone(), env_vars, exp)
                    };

                    let cwd = match &hook.cwd {
                        Some(rel) => work_dir.join(rel),
                        None => work_dir,
                    };

                    OutputHandler::print_info(&format!(
                        "[local / {}] Running deferred hook...",
                        stage_key
                    ));
                    OutputHandler::print_command_start(&expanded);
                    let t0 = std::time::Instant::now();
                    let ret = ws_core::workspace::run_shell_command(&expanded, &cwd, Some(&env_vars));
                    let elapsed = t0.elapsed().as_secs_f64();
                    OutputHandler::print_command_done(&expanded, elapsed, ret == 0, ret);
                    if ret != 0 && !hook.continue_on_error {
                        local_rc = ret;
                        break;
                    }
                }
                session.close().await;
                return Ok(local_rc);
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

pub fn execute_remote_start(
    manager: &WorkspaceManager,
    worker_name: Option<&str>,
    ws_name: &str,
    start_ws_args: &[String],
    detached: bool,
    no_sync: bool,
    no_watch: bool,
    attach_mode: Option<&str>,
    expose_lan: bool,
    client_lan_ip: Option<&str>,
) -> Result<(), String> {
    let orch = WorkerOrchestrator::from_project(&manager.config.project_root, worker_name)
        .map_err(|e| e.to_string())?;

    let (remote_project_dir, tunnel_state, watch_state) = run_async(orch.start_remote_services(
        manager,
        ws_name,
        start_ws_args,
        no_sync,
        no_watch,
        expose_lan,
        client_lan_ip,
    ))?;

    if let Some(ref ts) = tunnel_state {
        let lan_display_ip = if ts.bind_addr == "0.0.0.0" {
            ts.lan_ip.as_deref().or(client_lan_ip)
        } else {
            None
        };
        let scope_label = if lan_display_ip.is_some() {
            "LAN-exposed "
        } else {
            ""
        };
        OutputHandler::print_success(&format!(
            "Services started on '{}' with {} {}forwarded port(s) (tunnel PID {}):",
            orch.resolved.name,
            ts.forwards.len(),
            scope_label,
            ts.pid
        ));
        let mut shifted_any = false;
        for f in &ts.forwards {
            if let Some(ip) = lan_display_ip {
                println!(
                    "  • %{} ({}) -> http://{}:{} (remote :{}) [LAN]",
                    f.service, f.port_name, ip, f.local_port, f.remote_port
                );
                if f.local_port != f.remote_port {
                    shifted_any = true;
                }
            } else {
                println!(
                    "  • %{} ({}) -> http://127.0.0.1:{} (remote :{})",
                    f.service, f.port_name, f.local_port, f.remote_port
                );
            }
        }
        if shifted_any {
            OutputHandler::print_warning(
                "One or more local ports were busy and shifted; remote SERVICE_URL_LAN values still point to the original remote port(s).",
            );
        }
    } else {
        OutputHandler::print_success(&format!(
            "Services started on worker '{}'.",
            orch.resolved.name
        ));
    }

    if let Some(ref ws) = watch_state {
        OutputHandler::print_info(&format!(
            "Live file-sync watcher active (PID {}) -> '{}' (repos, workspace & project files).",
            ws.pid, orch.resolved.name
        ));
    }

    if !detached {
        let mut attach_args = vec![
            "attach".to_string(),
            format!("@{}", ws_name),
            "--all".to_string(),
        ];
        if let Some(m) = attach_mode {
            attach_args.push("--mode".to_string());
            attach_args.push(m.to_string());
        }
        let rc = run_async(async {
            let session = orch.connect().await?;
            let env_prefix =
                build_remote_attach_env_prefix(&orch.resolved.name, tunnel_state.as_ref());
            let cmd = format!(
                "{}{}",
                env_prefix,
                orch.build_remote_ws_cmd(&remote_project_dir, &attach_args)
            );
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
    repo_specs: Vec<(String, ResolvedToolchainSpec)>,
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
            let extra_cmds = collect_repo_commands(&app_config, Some(repo_cfg));
            let spec = resolve_toolchain_spec(
                &root,
                app_config.toolchain.as_ref(),
                repo_cfg.toolchain.as_ref(),
                sample_checkout.as_deref(),
                &extra_cmds,
            );
            repo_specs.push((r_name, spec));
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
        "Verifying SSH connection, worker opt-in, and mise toolchain manager for '{}' ({})...",
        name, host
    ));
    let report = run_async(WorkerOrchestrator::verify_config(
        name,
        &cfg,
        HostKeyPolicy::default(),
    ))?;

    if report.mise_bin.trim().is_empty() {
        return Err(format!(
            "Worker '{}' has no 'mise' binary enabled. Run 'ws worker enable' on the worker first.",
            name
        ));
    }

    OutputHandler::print_success(&format!(
        "Verified '{}' ({}, ws {}, mise: {}, pkg: {}, allow-sys-packages: {}, {}c).",
        name,
        report.hostname,
        report.ws_version,
        report.mise_bin,
        if report.pkg_manager.is_empty() {
            "none"
        } else {
            report.pkg_manager.as_str()
        },
        if report.allow_sys_packages { "yes" } else { "no" },
        report.cpus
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
                        "Toolchains only  (install mise tools & OS packages; bootstrap workspaces on first use)",
                        "Full warm-up     (bootstrap projects, sync workspaces & install toolchains)",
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

    // Load local worker-wide backing services so they can be mirrored onto the new worker
    let local_services: std::collections::BTreeMap<String, ws_core::models::InfraServiceConfig> =
        worker_host_config_path()
            .ok()
            .and_then(|p| load_worker_host_config(&p).ok())
            .map(|h| h.services.into_iter().collect())
            .unwrap_or_default();

    // Print structured table summary of everything that will be created/downloaded
    println!();
    OutputHandler::print_info("Planned Worker Registration:");
    let mut reg_table = Table::new();
    reg_table
        .load_preset(UTF8_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic);
    reg_table.set_header(vec![
        "Worker",
        "Host",
        "mise",
        "Sys Pkgs",
        "Services",
        "Remote Root",
        "Default",
    ]);
    reg_table.add_row(vec![
        name,
        cfg.host.as_str(),
        report.mise_bin.as_str(),
        if report.allow_sys_packages {
            "auto"
        } else {
            "manual"
        },
        if report.container_runtime.is_empty() {
            "none"
        } else {
            report.container_runtime.as_str()
        },
        cfg.remote_root.as_str(),
        if default { "yes" } else { "no" },
    ]);
    println!("{reg_table}");

    if !local_services.is_empty() {
        println!();
        if report.container_runtime.is_empty() {
            OutputHandler::print_warning(&format!(
                "Worker '{}' has no container runtime (docker/podman) — {} local backing service(s) will not be mirrored.",
                name,
                local_services.len()
            ));
        } else {
            OutputHandler::print_info("Backing Services to Mirror (from local):");
            let mut svc_table = Table::new();
            svc_table
                .load_preset(UTF8_FULL_CONDENSED)
                .set_content_arrangement(ContentArrangement::Dynamic);
            svc_table.set_header(vec!["Service", "Image / Preset", "Port", "Env Keys"]);
            for (svc_name, svc_cfg) in &local_services {
                let target = if let Some(ref ext) = svc_cfg.external_url {
                    ext.clone()
                } else if let Some(ref img) = svc_cfg.image {
                    img.clone()
                } else {
                    let base = svc_cfg.preset.as_deref().unwrap_or(svc_name.as_str());
                    match svc_cfg.version.as_deref() {
                        Some(v) => format!("{}:{}", base, v),
                        None => base.to_string(),
                    }
                };
                let port_str = svc_cfg
                    .port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "default".to_string());
                let mut keys: Vec<&String> = svc_cfg.env.keys().collect();
                keys.sort();
                let env_str = if keys.is_empty() {
                    "-".to_string()
                } else {
                    keys.into_iter().cloned().collect::<Vec<_>>().join(", ")
                };
                svc_table.add_row(vec![svc_name.clone(), target, port_str, env_str]);
            }
            println!("{svc_table}");
        }
    }

    if warmup_mode != WarmupMode::None && !selected_indices.is_empty() {
        println!();
        OutputHandler::print_info("Toolchains & System Packages to Provision:");
        let mut tc_table = Table::new();
        tc_table
            .load_preset(UTF8_FULL_CONDENSED)
            .set_content_arrangement(ContentArrangement::Dynamic);
        tc_table.set_header(vec![
            "Project / Repo",
            "mise Tools",
            "System Packages",
            "PHP Exts",
        ]);
        for &idx in &selected_indices {
            let proj = &discovered[idx];
            for (r_name, spec) in &proj.repo_specs {
                let tools_str = if spec.tools.is_empty() {
                    "-".to_string()
                } else {
                    spec.tools
                        .iter()
                        .map(|(k, v)| format!("{}@{}", k, v))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let pkgs_str = if spec.system_packages.is_empty() {
                    "-".to_string()
                } else {
                    spec.system_packages.join(", ")
                };
                let exts_str = if spec.php_extensions.is_empty() {
                    "-".to_string()
                } else {
                    spec.php_extensions.join(", ")
                };
                tc_table.add_row(vec![
                    format!("{}/%{}", proj.name, r_name),
                    tools_str,
                    pkgs_str,
                    exts_str,
                ]);
            }
        }
        println!("{tc_table}");
        if !report.allow_sys_packages {
            OutputHandler::print_warning(
                "Note: --allow-sys-packages is not enabled on this worker; missing OS packages will be printed as a manual install command.",
            );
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

    // Persist worker immediately now that SSH + opt-in + mise are verified and user confirmed
    let cfg_for_services = cfg.clone();
    let path = add_worker(name, cfg, default).map_err(|e| e.to_string())?;
    OutputHandler::print_success(&format!(
        "Registered worker '{}' ({}, ws {}, mise: {}, {}c) in {}",
        name,
        report.hostname,
        report.ws_version,
        report.mise_bin,
        report.cpus,
        path.display()
    ));

    // Mirror all local worker-wide backing services onto the newly added worker
    if !local_services.is_empty() && !report.container_runtime.is_empty() {
        let svc_orch = WorkerOrchestrator::with_resolved(
            ws_core::worker::config::ResolvedWorker {
                name: name.to_string(),
                config: cfg_for_services,
                project_name: String::new(),
                sync: ws_core::worker::config::WorkerSyncConfig::default(),
            },
            HostKeyPolicy::default(),
        );
        if let Err(e) = mirror_local_services_to_worker(&svc_orch, &local_services) {
            OutputHandler::print_warning(&format!(
                "Backing service mirroring encountered an error (worker '{}' remains registered): {}",
                name, e
            ));
        }
    }

    if warmup_mode == WarmupMode::None || selected_indices.is_empty() {
        return Ok(());
    }

    // Execute warm-up steps (warn on partial failures without losing registration)
    let mut warmed_specs: HashSet<String> = HashSet::new();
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
            let caps = orch.query_worker_capabilities_with_session(&session).await?;

            // Warm each unique toolchain spec
            for (r_name, spec) in &proj.repo_specs {
                if !warmed_specs.insert(spec.spec_hash.clone()) {
                    continue;
                }
                println!();
                let tools_label = spec
                    .tools
                    .iter()
                    .map(|(k, v)| format!("{}@{}", k, v))
                    .collect::<Vec<_>>()
                    .join(", ");
                OutputHandler::print_info(&format!(
                    "Warming toolchain ({}) for {}/%{} on '{}'...",
                    if tools_label.is_empty() {
                        "system packages"
                    } else {
                        &tools_label
                    },
                    proj.name,
                    r_name,
                    name
                ));
                let warm_cfg_path = format!(
                    "{}/.ws-mise-warm/{}.toml",
                    orch.resolved.config.remote_root, spec.spec_hash
                );
                orch.warm_toolchain_with_session(&session, &caps, &warm_cfg_path, spec)
                    .await?;
            }

            if warmup_mode == WarmupMode::Full {
                for ws_n in &proj.active_workspaces {
                    println!();
                    OutputHandler::print_info(&format!(
                        "Syncing {}/@{} and provisioning toolchains on '{}'...",
                        proj.name, ws_n, name
                    ));
                    let (remote_project_dir, _, _) = orch
                        .sync_workspace_with_session(&session, &proj_mgr, ws_n, None, false)
                        .await?;
                    let _ = orch
                        .ensure_workspace_toolchains_with_session(
                            &session,
                            &proj_mgr,
                            ws_n,
                            &caps,
                            &remote_project_dir,
                        )
                        .await?;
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
