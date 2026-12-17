use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::errors::{Result, WSError};
use crate::utils::get_iso_timestamp;
use crate::worker::config::{resolve_worker, ResolvedWorker};
use crate::worker::ssh::{HostKeyPolicy, SshSession};
use crate::worker::ssh_config::resolve_ssh_target;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortForwardSpec {
    pub service: String,
    pub port_name: String,
    pub remote_port: u16,
    pub local_port: u16,
}

fn default_bind_addr() -> String {
    "127.0.0.1".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelState {
    pub worker: String,
    pub workspace: String,
    pub pid: u32,
    pub started_at: String,
    #[serde(default = "default_bind_addr")]
    pub bind_addr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_ip: Option<String>,
    pub forwards: Vec<PortForwardSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceWorkersState {
    #[serde(default)]
    pub workers: HashMap<String, MirroredWorkerRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MirroredWorkerRecord {
    pub remote_project_dir: String,
    pub last_synced_at: String,
}

pub fn workers_meta_dir(workspace_dir: &Path) -> PathBuf {
    workspace_dir.join(".ws").join("workers")
}

pub fn tunnel_state_path(workspace_dir: &Path, worker_name: &str) -> PathBuf {
    workers_meta_dir(workspace_dir).join(format!("{}-tunnel.json", worker_name))
}

pub fn watch_state_path(workspace_dir: &Path, worker_name: &str) -> PathBuf {
    workers_meta_dir(workspace_dir).join(format!("{}-watch.json", worker_name))
}

pub fn workspace_workers_state_path(workspace_dir: &Path) -> PathBuf {
    workers_meta_dir(workspace_dir).join("state.json")
}

pub fn record_mirrored_worker(
    workspace_dir: &Path,
    worker_name: &str,
    remote_project_dir: &str,
) -> Result<()> {
    let dir = workers_meta_dir(workspace_dir);
    fs::create_dir_all(&dir)?;
    let path = workspace_workers_state_path(workspace_dir);
    let mut state = load_workspace_workers_state(workspace_dir);
    state.workers.insert(
        worker_name.to_string(),
        MirroredWorkerRecord {
            remote_project_dir: remote_project_dir.to_string(),
            last_synced_at: get_iso_timestamp(),
        },
    );
    fs::write(&path, serde_json::to_string_pretty(&state)?)?;
    Ok(())
}

pub fn load_workspace_workers_state(workspace_dir: &Path) -> WorkspaceWorkersState {
    let path = workspace_workers_state_path(workspace_dir);
    if !path.is_file() {
        return WorkspaceWorkersState::default();
    }
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use nix::sys::signal::kill;
        use nix::unistd::Pid;
        kill(Pid::from_raw(pid as i32), None).is_ok()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn terminate_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let _ = kill(Pid::from_raw(pid as i32), Signal::SIGTERM);
    }
}

pub fn get_active_tunnel(workspace_dir: &Path, worker_name: &str) -> Option<TunnelState> {
    let path = tunnel_state_path(workspace_dir, worker_name);
    if !path.is_file() {
        return None;
    }
    let state: TunnelState = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())?;
    if is_pid_alive(state.pid) {
        Some(state)
    } else {
        let _ = fs::remove_file(&path);
        None
    }
}

pub fn list_active_tunnels(workspace_dir: &Path) -> Vec<TunnelState> {
    let dir = workers_meta_dir(workspace_dir);
    let mut out = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(worker_name) = name.strip_suffix("-tunnel.json") {
            if let Some(st) = get_active_tunnel(workspace_dir, worker_name) {
                out.push(st);
            }
        }
    }
    out
}

pub fn stop_tunnel(workspace_dir: &Path, worker_name: &str) -> bool {
    let path = tunnel_state_path(workspace_dir, worker_name);
    if let Some(st) = get_active_tunnel(workspace_dir, worker_name) {
        terminate_pid(st.pid);
        // Wait briefly for the old tunnel daemon to exit and release its bound sockets
        // so a subsequent 1:1 mirrored tunnel can immediately re-bind the same ports.
        for _ in 0..40 {
            if !is_pid_alive(st.pid) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = fs::remove_file(&path);
        true
    } else {
        let _ = fs::remove_file(&path);
        false
    }
}

pub fn stop_all_tunnels(workspace_dir: &Path) {
    for st in list_active_tunnels(workspace_dir) {
        stop_tunnel(workspace_dir, &st.worker);
    }
}

/// Parse remote `.ws/services.json` content into `PortForwardSpec`s.
pub fn parse_services_json_ports(services_json: &str) -> Vec<PortForwardSpec> {
    let mut specs = Vec::new();
    let val: serde_json::Value = match serde_json::from_str(services_json) {
        Ok(v) => v,
        Err(_) => return specs,
    };
    let services = match val.get("services").and_then(|s| s.as_object()) {
        Some(m) => m,
        None => return specs,
    };

    for (svc_name, svc_val) in services {
        let mut seen_ports = std::collections::HashSet::new();
        if let Some(ports_map) = svc_val.get("ports").and_then(|p| p.as_object()) {
            if !ports_map.is_empty() {
                // Prefer named ports / "default" over numeric aliases like "0" when deduplicating
                let mut entries: Vec<(&String, &serde_json::Value)> = ports_map.iter().collect();
                entries.sort_by(|(a, _), (b, _)| {
                    let a_num = a.chars().all(|c| c.is_ascii_digit());
                    let b_num = b.chars().all(|c| c.is_ascii_digit());
                    a_num.cmp(&b_num).then_with(|| a.cmp(b))
                });
                for (port_name, port_val) in entries {
                    if let Some(p) = port_val.as_u64().and_then(|n| u16::try_from(n).ok()) {
                        if seen_ports.insert(p) {
                            specs.push(PortForwardSpec {
                                service: svc_name.clone(),
                                port_name: port_name.clone(),
                                remote_port: p,
                                local_port: p,
                            });
                        }
                    }
                }
                continue;
            }
        }
        if let Some(p) = svc_val
            .get("port")
            .and_then(|v| v.as_u64())
            .and_then(|n| u16::try_from(n).ok())
        {
            if seen_ports.insert(p) {
                specs.push(PortForwardSpec {
                    service: svc_name.clone(),
                    port_name: "default".to_string(),
                    remote_port: p,
                    local_port: p,
                });
            }
        }
    }
    specs.sort_by(|a, b| a.service.cmp(&b.service).then(a.remote_port.cmp(&b.remote_port)));
    specs
}

/// Spawn a detached background `ws _worker-daemon tunnel` process for port forwarding.
pub fn spawn_detached_tunnel(
    project_root: &Path,
    workspace_dir: &Path,
    workspace_name: &str,
    worker_name: &str,
    forwards: &[PortForwardSpec],
    bind_addr: &str,
    lan_ip: Option<&str>,
) -> Result<TunnelState> {
    stop_tunnel(workspace_dir, worker_name);

    let meta_dir = workers_meta_dir(workspace_dir);
    fs::create_dir_all(&meta_dir)?;
    let log_path = meta_dir.join(format!("{}-tunnel.log", worker_name));
    let log_file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    let log_err = log_file.try_clone()?;

    let exe = std::env::current_exe()?;
    let forwards_json = serde_json::to_string(forwards)?;

    let mut cmd = Command::new(exe);
    cmd.arg("_worker-daemon")
        .arg("tunnel")
        .arg("--project")
        .arg(project_root)
        .arg("--workspace-dir")
        .arg(workspace_dir)
        .arg("--workspace")
        .arg(workspace_name)
        .arg("--worker")
        .arg(worker_name)
        .arg("--forwards")
        .arg(&forwards_json)
        .arg("--bind")
        .arg(bind_addr);
    if let Some(ip) = lan_ip {
        cmd.arg("--lan-ip").arg(ip);
    }
    cmd.stdin(Stdio::null())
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
        WSError::Worker(format!("Failed to spawn background tunnel daemon: {}", e))
    })?;
    let pid = child.id();

    // Wait up to 5 seconds for the tunnel daemon to bind ports and write its state JSON.
    let state_path = tunnel_state_path(workspace_dir, worker_name);
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(100));
        if state_path.is_file() {
            if let Ok(content) = fs::read_to_string(&state_path) {
                if let Ok(st) = serde_json::from_str::<TunnelState>(&content) {
                    if st.pid == pid {
                        return Ok(st);
                    }
                }
            }
        }
        if !is_pid_alive(pid) {
            let log_hint = fs::read_to_string(&log_path).unwrap_or_default();
            return Err(WSError::Worker(format!(
                "Tunnel daemon exited early: {}",
                log_hint.trim()
            )));
        }
    }

    Err(WSError::Worker(format!(
        "Timed out waiting for tunnel daemon to start (see '{}')",
        log_path.display()
    )))
}

/// Long-running async loop executed by `ws _worker-daemon tunnel`.
pub async fn run_tunnel_daemon(
    project_root: &Path,
    workspace_dir: &Path,
    workspace_name: &str,
    worker_name: &str,
    forwards: Vec<PortForwardSpec>,
    bind_addr: &str,
    lan_ip: Option<String>,
) -> Result<()> {
    let resolved: ResolvedWorker = resolve_worker(project_root, Some(worker_name))?;
    let ssh_target = resolve_ssh_target(&resolved.config)?;
    let session = SshSession::connect(&ssh_target, HostKeyPolicy::default()).await?;

    let mut bound_forwards = Vec::new();
    let mut tasks = Vec::new();

    for spec in forwards {
        // Strict 1:1 port mirroring: local port must match remote port so SERVICE_URL /
        // SERVICE_URL_LAN / OAuth / CORS URLs stay consistent across both machines.
        let bound = session
            .forward_local_port_on(
                bind_addr,
                spec.remote_port,
                "127.0.0.1".to_string(),
                spec.remote_port,
            )
            .await
            .map_err(|e| {
                WSError::Worker(format!(
                    "Failed to mirror remote port :{} for %{} locally on {}:{} ({}). Stop the conflicting local process or restart the remote workspace.",
                    spec.remote_port, spec.service, bind_addr, spec.remote_port, e
                ))
            })?;
        tasks.push(bound.1);
        bound_forwards.push(PortForwardSpec {
            service: spec.service,
            port_name: spec.port_name,
            remote_port: spec.remote_port,
            local_port: bound.0,
        });
    }

    let state = TunnelState {
        worker: worker_name.to_string(),
        workspace: workspace_name.to_string(),
        pid: std::process::id(),
        started_at: get_iso_timestamp(),
        bind_addr: bind_addr.to_string(),
        lan_ip,
        forwards: bound_forwards,
    };
    let meta_dir = workers_meta_dir(workspace_dir);
    fs::create_dir_all(&meta_dir)?;
    let state_path = tunnel_state_path(workspace_dir, worker_name);
    fs::write(&state_path, serde_json::to_string_pretty(&state)?)?;

    // Wait for SIGTERM or SIGINT
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }

    for t in tasks {
        t.abort();
    }
    session.close().await;
    let _ = fs::remove_file(&state_path);
    Ok(())
}
