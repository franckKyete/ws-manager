use ws_core::daemon::{get_daemon_pid_file, is_standalone_daemon_running, run_daemon_loop_with};
use ws_core::plugin::PluginRuntime;
use ws_core::utils::ensure_directory;

pub fn execute_daemon(interval: Option<u64>) -> Result<(), String> {
    let tick = interval.unwrap_or(3);

    let (active, existing_pid) = is_standalone_daemon_running();
    let current_pid = std::process::id() as i32;
    if active && existing_pid != Some(current_pid) {
        return Err(format!(
            "ws daemon is already running (PID {}).",
            existing_pid.unwrap_or(0)
        ));
    }

    let pid_file = get_daemon_pid_file();
    if let Some(parent) = pid_file.parent() {
        ensure_directory(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&pid_file, current_pid.to_string()).map_err(|e| e.to_string())?;

    run_daemon_loop_with(tick, plugin_runtime());

    // clean up pid file on exit (only if it's still ours)
    if pid_file.is_file() {
        if let Ok(content) = std::fs::read_to_string(&pid_file) {
            if content.trim().parse::<i32>().ok() == Some(current_pid) {
                let _ = std::fs::remove_file(&pid_file);
            }
        }
    }
    Ok(())
}

/// The daemon is the only supervisor of long-running plugins.
#[cfg(target_os = "linux")]
fn plugin_runtime() -> Option<Box<dyn PluginRuntime>> {
    use ws_plugin_host::paths::PluginDirs;
    use ws_plugin_host::runtime::HostRuntime;
    use ws_plugin_host::supervisor::SupervisorConfig;

    let mut config = SupervisorConfig::new(PluginDirs::from_user_dirs()?);
    config.reserved = crate::helpers::KNOWN_COMMANDS
        .iter()
        .map(|c| c.to_string())
        .chain(["plugin".to_string()])
        .collect();
    let roots = || ws_core::registry::list_registered_projects(None, false);
    Some(Box::new(HostRuntime::new(
        config,
        std::sync::Arc::new(roots),
    )))
}

/// Plugins need the Linux sandbox.
#[cfg(not(target_os = "linux"))]
fn plugin_runtime() -> Option<Box<dyn PluginRuntime>> {
    None
}
