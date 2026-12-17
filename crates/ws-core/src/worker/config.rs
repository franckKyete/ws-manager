use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::errors::{Result, WSError};
use crate::models::{is_private_val, InfraServiceConfig};

pub const GLOBAL_WORKERS_FILENAME: &str = "workers.yml";
pub const WORKER_HOST_FILENAME: &str = "worker-host.yml";
pub const PROJECT_WORKERS_REL_PATH: &str = ".ws/workers.yml";
pub const DEFAULT_REMOTE_ROOT: &str = "~/ws-workers";
pub const DEFAULT_WS_BIN: &str = "ws";
pub const DEFAULT_SSH_PORT: u16 = 22;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHostConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_at: Option<String>,
    #[serde(default = "default_remote_root")]
    pub allowed_root: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mise_bin: Option<String>,
    #[serde(default)]
    pub allow_sys_packages: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pkg_manager: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub services: HashMap<String, InfraServiceConfig>,
}

fn default_ssh_port() -> u16 {
    DEFAULT_SSH_PORT
}

impl Default for WorkerHostConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            enabled_at: None,
            allowed_root: default_remote_root(),
            ssh_port: DEFAULT_SSH_PORT,
            container_runtime: None,
            mise_bin: None,
            allow_sys_packages: false,
            pkg_manager: None,
            services: HashMap::new(),
        }
    }
}

/// Detect `mise` binary on PATH or standard `~/.local/bin/mise`.
pub fn detect_local_mise() -> Option<String> {
    let mut candidates = vec!["mise".to_string()];
    if let Some(home) = dirs::home_dir() {
        let local_mise = home.join(".local").join("bin").join("mise");
        if local_mise.is_file() {
            candidates.insert(0, local_mise.to_string_lossy().to_string());
        }
    }
    for bin in candidates {
        if std::process::Command::new(&bin)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some(bin);
        }
    }
    None
}

/// Install `mise` into `~/.local/bin/mise` using the official user-space installer (no root required).
pub fn install_local_mise() -> Result<String> {
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg("curl -fsSL https://mise.run | sh")
        .status()
        .map_err(|e| WSError::Worker(format!("Failed to run mise installer: {}", e)))?;
    if !status.success() {
        return Err(WSError::Worker(format!(
            "mise installer exited with status {}",
            status
        )));
    }
    detect_local_mise().ok_or_else(|| {
        WSError::Worker(
            "mise installer finished, but 'mise' binary was not found on PATH or ~/.local/bin/mise."
                .to_string(),
        )
    })
}

/// Detect the local OS package manager (`apt`, `dnf`, `pacman`, `apk`).
pub fn detect_local_pkg_manager() -> Option<String> {
    for (bin, name) in [
        ("apt-get", "apt"),
        ("dnf", "dnf"),
        ("pacman", "pacman"),
        ("apk", "apk"),
    ] {
        if std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {} >/dev/null 2>&1", bin))
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Check if non-interactive `sudo -n true` succeeds on this host.
pub fn check_passwordless_sudo() -> bool {
    std::process::Command::new("sudo")
        .args(["-n", "true"])
        .status()
        .is_ok_and(|s| s.success())
}

/// Detect a working local container runtime (`docker` or `podman`) usable without sudo.
pub fn detect_local_container_runtime(preferred: Option<&str>) -> Result<String> {
    let candidates: Vec<&str> = match preferred {
        Some(p) if !p.trim().is_empty() => vec![p.trim()],
        _ => vec!["docker", "podman"],
    };

    let mut last_err = None;
    for bin in &candidates {
        match std::process::Command::new(bin).arg("info").output() {
            Ok(out) if out.status.success() => return Ok((*bin).to_string()),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                last_err = Some(format!(
                    "'{} info' failed: {}",
                    bin,
                    if stderr.is_empty() {
                        format!("exit {}", out.status)
                    } else {
                        stderr
                    }
                ));
            }
            Err(e) => {
                last_err = Some(format!("'{}' not found ({})", bin, e));
            }
        }
    }

    Err(WSError::Worker(format!(
        "No working container runtime (docker or podman) detected on this worker ({}). \
         Install Docker or Podman and ensure the current user can run '{} info' without sudo.",
        last_err.unwrap_or_else(|| "none available".to_string()),
        candidates[0]
    )))
}

pub fn worker_host_config_path() -> Result<PathBuf> {
    if let Ok(override_path) = std::env::var("WS_WORKER_HOST_CONFIG") {
        if !override_path.trim().is_empty() {
            return Ok(PathBuf::from(override_path));
        }
    }
    let home = dirs::home_dir()
        .ok_or_else(|| WSError::Config("Could not determine home directory".to_string()))?;
    Ok(home.join(".config").join("ws").join(WORKER_HOST_FILENAME))
}

pub fn load_worker_host_config(path: &Path) -> Result<WorkerHostConfig> {
    if !path.is_file() {
        return Ok(WorkerHostConfig::default());
    }
    let content = fs::read_to_string(path)?;
    if content.trim().is_empty() {
        return Ok(WorkerHostConfig::default());
    }
    serde_yaml::from_str(&content).map_err(|e| {
        WSError::Config(format!(
            "Failed to parse worker host config '{}': {}",
            path.display(),
            e
        ))
    })
}

pub fn save_worker_host_config(path: &Path, cfg: &WorkerHostConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = serde_yaml::to_string(cfg)?;
    fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Best-effort detection of the local sshd listening port from `/etc/ssh/sshd_config`.
pub fn detect_local_sshd_port() -> u16 {
    if let Ok(content) = fs::read_to_string("/etc/ssh/sshd_config") {
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            if let (Some(key), Some(val)) = (parts.next(), parts.next()) {
                if key.eq_ignore_ascii_case("Port") {
                    if let Ok(port) = val.parse::<u16>() {
                        return port;
                    }
                }
            }
        }
    }
    DEFAULT_SSH_PORT
}

/// Verify that an SSH server is actively listening on `port` and returns an `SSH-` banner.
pub fn check_local_sshd(port: u16) -> Result<String> {
    use std::io::{BufRead, BufReader};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
    use std::time::Duration;

    let timeout = Duration::from_secs(2);
    let addrs = [
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
    ];

    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(timeout));
                let mut reader = BufReader::new(stream);
                let mut banner = String::new();
                match reader.read_line(&mut banner) {
                    Ok(n) if n > 0 && banner.starts_with("SSH-") => {
                        return Ok(banner.trim().to_string());
                    }
                    Ok(_) => {
                        return Err(WSError::Ssh(format!(
                            "Port {} is open locally, but did not return an SSH server banner (got '{}').",
                            port,
                            banner.trim()
                        )));
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                    }
                }
            }
            Err(e) => {
                last_err = Some(e.to_string());
            }
        }
    }

    let hint = if cfg!(target_os = "macos") {
        "Enable Remote Login in System Settings -> General -> Sharing -> Remote Login."
    } else {
        "Start and enable the SSH server with: sudo systemctl enable --now sshd (or 'ssh' on Debian/Ubuntu)."
    };
    Err(WSError::Ssh(format!(
        "No running SSH server detected on local port {} ({}). {}",
        port,
        last_err.unwrap_or_else(|| "connection refused".to_string()),
        hint
    )))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSyncConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerConfig {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    #[serde(default = "default_remote_root")]
    pub remote_root: String,
    #[serde(default = "default_ws_bin")]
    pub ws_bin: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "is_default_sync")]
    pub sync: WorkerSyncConfig,
}

fn default_remote_root() -> String {
    DEFAULT_REMOTE_ROOT.to_string()
}

fn default_ws_bin() -> String {
    DEFAULT_WS_BIN.to_string()
}

fn is_default_sync(sync: &WorkerSyncConfig) -> bool {
    sync.exclude.is_empty() && sync.include.is_empty()
}

impl WorkerConfig {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            user: None,
            port: None,
            identity_file: None,
            remote_root: default_remote_root(),
            ws_bin: default_ws_bin(),
            env: HashMap::new(),
            sync: WorkerSyncConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkersFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_worker: Option<String>,
    #[serde(default)]
    pub workers: HashMap<String, WorkerConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectWorkersOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_worker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_default_sync")]
    pub sync: WorkerSyncConfig,
}

#[derive(Debug, Clone)]
pub struct ResolvedWorker {
    pub name: String,
    pub config: WorkerConfig,
    pub project_name: String,
    pub sync: WorkerSyncConfig,
}

pub fn global_workers_path() -> Result<PathBuf> {
    if let Ok(override_path) = std::env::var("WS_WORKERS_CONFIG") {
        if !override_path.trim().is_empty() {
            return Ok(PathBuf::from(override_path));
        }
    }
    let home = dirs::home_dir()
        .ok_or_else(|| WSError::Config("Could not determine home directory".to_string()))?;
    Ok(home.join(".config").join("ws").join(GLOBAL_WORKERS_FILENAME))
}

pub fn load_global_workers() -> Result<WorkersFile> {
    let path = global_workers_path()?;
    load_workers_file(&path)
}

pub fn load_workers_file(path: &Path) -> Result<WorkersFile> {
    if !path.is_file() {
        return Ok(WorkersFile::default());
    }
    let content = fs::read_to_string(path)?;
    if content.trim().is_empty() {
        return Ok(WorkersFile::default());
    }
    serde_yaml::from_str(&content).map_err(|e| {
        WSError::Config(format!(
            "Failed to parse worker config '{}': {}",
            path.display(),
            e
        ))
    })
}

pub fn save_global_workers(file: &WorkersFile) -> Result<PathBuf> {
    let path = global_workers_path()?;
    save_workers_file(&path, file)?;
    Ok(path)
}

pub fn save_workers_file(path: &Path, file: &WorkersFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = serde_yaml::to_string(file)?;
    fs::write(path, content)?;
    Ok(())
}

pub fn load_project_override(project_root: &Path) -> Result<ProjectWorkersOverride> {
    let path = project_root.join(PROJECT_WORKERS_REL_PATH);
    if !path.is_file() {
        return Ok(ProjectWorkersOverride::default());
    }
    let content = fs::read_to_string(&path)?;
    if content.trim().is_empty() {
        return Ok(ProjectWorkersOverride::default());
    }
    serde_yaml::from_str(&content).map_err(|e| {
        WSError::Config(format!(
            "Failed to parse project worker override '{}': {}",
            path.display(),
            e
        ))
    })
}

pub fn derive_project_name(project_root: &Path, project_override: &ProjectWorkersOverride) -> String {
    if let Some(ref name) = project_override.project_name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    project_root
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("ws-project")
        .to_string()
}

pub fn merge_sync_configs(
    global: &WorkerSyncConfig,
    project: &WorkerSyncConfig,
) -> WorkerSyncConfig {
    let mut exclude = global.exclude.clone();
    for pat in &project.exclude {
        if !exclude.contains(pat) {
            exclude.push(pat.clone());
        }
    }
    let mut include = global.include.clone();
    for pat in &project.include {
        if !include.contains(pat) {
            include.push(pat.clone());
        }
    }
    WorkerSyncConfig { exclude, include }
}

pub fn resolve_worker(
    project_root: &Path,
    explicit_name: Option<&str>,
) -> Result<ResolvedWorker> {
    let global = load_global_workers()?;
    let project_override = load_project_override(project_root)?;
    resolve_worker_from(&global, &project_override, project_root, explicit_name)
}

pub fn resolve_worker_from(
    global: &WorkersFile,
    project_override: &ProjectWorkersOverride,
    project_root: &Path,
    explicit_name: Option<&str>,
) -> Result<ResolvedWorker> {
    let name = match explicit_name {
        Some(n) if !n.trim().is_empty() => n.trim().to_string(),
        _ => project_override
            .default_worker
            .clone()
            .or_else(|| global.default_worker.clone())
            .ok_or_else(|| {
                WSError::Worker(
                    "No worker specified and no default_worker configured. Pass '-w <name>' or set a default with 'ws worker add <name> <host> --default'."
                        .to_string(),
                )
            })?,
    };

    let config = global.workers.get(&name).cloned().ok_or_else(|| {
        let available: Vec<&str> = global.workers.keys().map(|k| k.as_str()).collect();
        if available.is_empty() {
            WSError::Worker(format!(
                "Worker '{}' not found. No workers configured yet — run 'ws worker add <name> <host>'.",
                name
            ))
        } else {
            WSError::Worker(format!(
                "Worker '{}' not found. Configured workers: {}",
                name,
                available.join(", ")
            ))
        }
    })?;

    let sync = merge_sync_configs(&config.sync, &project_override.sync);
    let project_name = derive_project_name(project_root, project_override);

    Ok(ResolvedWorker {
        name,
        config,
        project_name,
        sync,
    })
}

pub fn add_worker(
    name: &str,
    config: WorkerConfig,
    set_default: bool,
) -> Result<PathBuf> {
    validate_worker_name(name)?;
    let mut file = load_global_workers()?;
    file.workers.insert(name.to_string(), config);
    if set_default || file.default_worker.is_none() {
        file.default_worker = Some(name.to_string());
    }
    save_global_workers(&file)
}

pub fn remove_worker(name: &str) -> Result<bool> {
    let mut file = load_global_workers()?;
    let removed = file.workers.remove(name).is_some();
    if removed {
        if file.default_worker.as_deref() == Some(name) {
            file.default_worker = file.workers.keys().next().cloned();
        }
        save_global_workers(&file)?;
    }
    Ok(removed)
}

pub fn set_default_worker(name: &str) -> Result<PathBuf> {
    let mut file = load_global_workers()?;
    if !file.workers.contains_key(name) {
        let mut avail: Vec<&str> = file.workers.keys().map(|s| s.as_str()).collect();
        avail.sort();
        return Err(WSError::Config(format!(
            "Worker '{}' not found. Configured workers: {}",
            name,
            if avail.is_empty() {
                "none".to_string()
            } else {
                avail.join(", ")
            }
        )));
    }
    file.default_worker = Some(name.to_string());
    save_global_workers(&file)
}

pub fn set_project_default_worker(project_root: &Path, name: &str) -> Result<PathBuf> {
    let global = load_global_workers()?;
    if !global.workers.contains_key(name) {
        return Err(WSError::Config(format!(
            "Worker '{}' not found in global workers config (~/.config/ws/workers.yml).",
            name
        )));
    }
    let path = project_root.join(PROJECT_WORKERS_REL_PATH);
    let mut ov = load_project_override(project_root)?;
    ov.default_worker = Some(name.to_string());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let yaml = serde_yaml::to_string(&ov).map_err(|e| {
        WSError::Config(format!("Failed to serialize project workers override: {}", e))
    })?;
    fs::write(&path, yaml)?;
    Ok(path)
}

pub fn validate_worker_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(WSError::Validation("Worker name cannot be empty".to_string()));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(WSError::Validation(format!(
            "Invalid worker name '{}': use only ASCII letters, digits, '-' or '_'.",
            name
        )));
    }
    Ok(())
}

/// Strip `private:` / `private_env:` blocks and inline `private:`/`local:` entries
/// from a `ws-project.yml` document while keeping `env:` and `secret:` intact.
/// Optional per-worker `env` overrides are merged into top-level `env:`.
pub fn strip_private_for_worker(
    raw_yaml: &str,
    worker_env: &HashMap<String, String>,
) -> Result<String> {
    let mut doc: serde_yaml::Value = serde_yaml::from_str(raw_yaml)?;

    if let Some(root) = doc.as_mapping_mut() {
        root.remove(serde_yaml::Value::String("private".to_string()));
        root.remove(serde_yaml::Value::String("private_env".to_string()));

        // Strip inline private:/local: entries from top-level env
        strip_private_inline_from_env_key(root, "env");

        // Merge top-level worker_env into top-level env (overrides local env on workers)
        merge_worker_env_into_env(root);

        // Strip inline private:/local: entries from workspace.env
        if let Some(ws_val) = root.get_mut(serde_yaml::Value::String("workspace".to_string())) {
            if let Some(ws_map) = ws_val.as_mapping_mut() {
                ws_map.remove(serde_yaml::Value::String("private".to_string()));
                ws_map.remove(serde_yaml::Value::String("private_env".to_string()));
                strip_private_inline_from_env_key(ws_map, "env");
                merge_worker_env_into_env(ws_map);
            }
        }

        // Strip private / private_env / inline private: from each repository, merge repo worker_env
        if let Some(repos_val) =
            root.get_mut(serde_yaml::Value::String("repositories".to_string()))
        {
            if let Some(repos_map) = repos_val.as_mapping_mut() {
                for (_, repo_val) in repos_map.iter_mut() {
                    if let Some(repo_map) = repo_val.as_mapping_mut() {
                        repo_map.remove(serde_yaml::Value::String("private".to_string()));
                        repo_map.remove(serde_yaml::Value::String("private_env".to_string()));
                        strip_private_inline_from_env_key(repo_map, "env");
                        merge_worker_env_into_env(repo_map);
                    }
                }
            }
        }

        // Merge per-worker env overrides into top-level env
        if !worker_env.is_empty() {
            let env_key = serde_yaml::Value::String("env".to_string());
            let env_entry = root
                .entry(env_key)
                .or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
            if let Some(env_map) = env_entry.as_mapping_mut() {
                for (k, v) in worker_env {
                    env_map.insert(
                        serde_yaml::Value::String(k.clone()),
                        serde_yaml::Value::String(v.clone()),
                    );
                }
            }
        }
    }

    Ok(serde_yaml::to_string(&doc)?)
}

fn strip_private_inline_from_env_key(map: &mut serde_yaml::Mapping, key: &str) {
    if let Some(env_val) = map.get_mut(serde_yaml::Value::String(key.to_string())) {
        if let Some(env_map) = env_val.as_mapping_mut() {
            let keys_to_remove: Vec<serde_yaml::Value> = env_map
                .iter()
                .filter_map(|(k, v)| {
                    if v.as_str().is_some_and(is_private_val) {
                        Some(k.clone())
                    } else {
                        None
                    }
                })
                .collect();
            for k in keys_to_remove {
                env_map.remove(&k);
            }
        }
    }
}

fn merge_worker_env_into_env(map: &mut serde_yaml::Mapping) {
    let Some(worker_env_val) = map.remove(serde_yaml::Value::String("worker_env".to_string()))
    else {
        return;
    };
    let Some(worker_env_map) = worker_env_val.as_mapping() else {
        return;
    };
    let env_key = serde_yaml::Value::String("env".to_string());
    let env_entry = map
        .entry(env_key)
        .or_insert_with(|| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    if let Some(env_map) = env_entry.as_mapping_mut() {
        for (k, v) in worker_env_map {
            env_map.insert(k.clone(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_private_for_worker_preserves_env_and_secret() {
        let yaml = r#"
schema_version: 3
env:
  NODE_ENV: development
  DATABASE_URL: "postgresql://localhost:5432/local_db"
  LOCAL_ONLY: "private:/opt/local"
  INLINE_SECRET: "secret:my_secret"
worker_env:
  DATABASE_URL: "postgresql://127.0.0.1:5442/worker_db"
secret:
  API_KEY: super_secret
private:
  HARDWARE_IP: 192.168.1.99
repositories:
  server:
    bare: bares/server.git
    checkout: server
    env:
      PORT: "8080"
      CACHE_DIR: "local:/tmp/cache"
      DB_PASS: "secret:pg_pass"
    worker_env:
      PORT: "9090"
    private:
      LOCAL_FLAG: "1"
"#;
        let mut overrides = HashMap::new();
        overrides.insert("CARGO_BUILD_JOBS".to_string(), "16".to_string());

        let out = strip_private_for_worker(yaml, &overrides).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&out).unwrap();
        let root = parsed.as_mapping().unwrap();

        assert!(!root.contains_key(serde_yaml::Value::String("private".to_string())));
        let env = root
            .get(serde_yaml::Value::String("env".to_string()))
            .unwrap()
            .as_mapping()
            .unwrap();
        assert_eq!(
            env.get(serde_yaml::Value::String("NODE_ENV".to_string()))
                .and_then(|v| v.as_str()),
            Some("development")
        );
        assert_eq!(
            env.get(serde_yaml::Value::String("DATABASE_URL".to_string()))
                .and_then(|v| v.as_str()),
            Some("postgresql://127.0.0.1:5442/worker_db")
        );
        assert!(!root.contains_key(serde_yaml::Value::String("worker_env".to_string())));
        assert_eq!(
            env.get(serde_yaml::Value::String("INLINE_SECRET".to_string()))
                .and_then(|v| v.as_str()),
            Some("secret:my_secret")
        );
        assert_eq!(
            env.get(serde_yaml::Value::String("CARGO_BUILD_JOBS".to_string()))
                .and_then(|v| v.as_str()),
            Some("16")
        );
        assert!(!env.contains_key(serde_yaml::Value::String("LOCAL_ONLY".to_string())));

        // Secret block preserved
        assert!(root.contains_key(serde_yaml::Value::String("secret".to_string())));

        // Repo private stripped, repo env + secret preserved
        let server = root
            .get(serde_yaml::Value::String("repositories".to_string()))
            .unwrap()
            .as_mapping()
            .unwrap()
            .get(serde_yaml::Value::String("server".to_string()))
            .unwrap()
            .as_mapping()
            .unwrap();
        assert!(!server.contains_key(serde_yaml::Value::String("private".to_string())));
        let server_env = server
            .get(serde_yaml::Value::String("env".to_string()))
            .unwrap()
            .as_mapping()
            .unwrap();
        assert!(!server_env.contains_key(serde_yaml::Value::String("CACHE_DIR".to_string())));
        assert_eq!(
            server_env
                .get(serde_yaml::Value::String("DB_PASS".to_string()))
                .and_then(|v| v.as_str()),
            Some("secret:pg_pass")
        );
        assert_eq!(
            server_env
                .get(serde_yaml::Value::String("PORT".to_string()))
                .and_then(|v| v.as_str()),
            Some("9090")
        );
    }

    #[test]
    fn test_resolve_worker_merges_project_override() {
        let mut global = WorkersFile {
            default_worker: Some("lan".to_string()),
            workers: HashMap::new(),
        };
        let mut w = WorkerConfig::new("192.168.1.50");
        w.sync.exclude = vec!["*.log".to_string()];
        global.workers.insert("lan".to_string(), w);
        global
            .workers
            .insert("cloud".to_string(), WorkerConfig::new("build.example.com"));

        let proj_override = ProjectWorkersOverride {
            default_worker: Some("cloud".to_string()),
            project_name: Some("custom-proj".to_string()),
            sync: WorkerSyncConfig {
                exclude: vec!["tmp/**".to_string()],
                include: vec![".env.test".to_string()],
            },
        };

        let resolved =
            resolve_worker_from(&global, &proj_override, Path::new("/tmp/myproj"), None).unwrap();
        assert_eq!(resolved.name, "cloud");
        assert_eq!(resolved.project_name, "custom-proj");
        assert_eq!(resolved.sync.exclude, vec!["tmp/**"]);
        assert_eq!(resolved.sync.include, vec![".env.test"]);

        let explicit = resolve_worker_from(
            &global,
            &proj_override,
            Path::new("/tmp/myproj"),
            Some("lan"),
        )
        .unwrap();
        assert_eq!(explicit.name, "lan");
        assert_eq!(explicit.sync.exclude, vec!["*.log", "tmp/**"]);
    }

    #[test]
    fn test_worker_host_config_roundtrip_and_sshd_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker-host.yml");

        // Missing file defaults to disabled
        let default_cfg = load_worker_host_config(&path).unwrap();
        assert!(!default_cfg.enabled);

        let enabled_cfg = WorkerHostConfig {
            enabled: true,
            enabled_at: Some("2026-12-12T18:00:00Z".to_string()),
            allowed_root: "~/ws-workers".to_string(),
            ssh_port: 2222,
            container_runtime: Some("docker".to_string()),
            mise_bin: Some("/home/u/.local/bin/mise".to_string()),
            allow_sys_packages: true,
            pkg_manager: Some("apt".to_string()),
            services: HashMap::new(),
        };
        save_worker_host_config(&path, &enabled_cfg).unwrap();
        let loaded = load_worker_host_config(&path).unwrap();
        assert_eq!(loaded, enabled_cfg);

        // Mock TCP server returning a valid SSH banner
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::Write;
            if let Ok((mut s, _)) = listener.accept() {
                let _ = s.write_all(b"SSH-2.0-OpenSSH_9.9\r\n");
            }
        });
        let banner = check_local_sshd(port).unwrap();
        assert_eq!(banner, "SSH-2.0-OpenSSH_9.9");

        // Mock TCP server returning a non-SSH banner should fail
        let bad_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bad_port = bad_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::Write;
            if let Ok((mut s, _)) = bad_listener.accept() {
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\n");
            }
        });
        assert!(check_local_sshd(bad_port).is_err());
    }
}
