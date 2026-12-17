use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::errors::{Result, WSError};
use crate::models::InfraServiceConfig;
use crate::worker::config::{
    detect_local_container_runtime, load_worker_host_config, save_worker_host_config,
    worker_host_config_path,
};
use crate::worker::ssh::shell_escape;
use crate::worker::ssh_config::expand_tilde;

pub fn sanitize_container_slug(raw: &str) -> String {
    let mut s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    s.trim_matches('-').to_string()
}

pub const INFRA_REGISTRY_REL_PATH: &str = ".ws/infra.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceScope {
    Worker,
    Project,
    Workspace,
}

impl ServiceScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Project => "project",
            Self::Workspace => "workspace",
        }
    }

    pub fn from_opt(raw: Option<&str>, default: Self) -> Result<Self> {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") => Ok(default),
            Some("worker") | Some("global") => Ok(Self::Worker),
            Some("project") => Ok(Self::Project),
            Some("workspace") => Ok(Self::Workspace),
            Some(other) => Err(WSError::Config(format!(
                "Invalid service scope '{}': expected 'workspace', 'project', or 'worker'.",
                other
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedInfraEndpoint {
    pub scope: String,
    pub host: String,
    pub port: u16,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfraRegistry {
    #[serde(default)]
    pub services: HashMap<String, ResolvedInfraEndpoint>,
}

impl InfraRegistry {
    pub fn load(workspace_dir: &Path) -> Option<Self> {
        let path = workspace_dir.join(INFRA_REGISTRY_REL_PATH);
        if !path.is_file() {
            return None;
        }
        fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn save(&self, workspace_dir: &Path) -> Result<PathBuf> {
        let path = workspace_dir.join(INFRA_REGISTRY_REL_PATH);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, serde_json::to_string_pretty(self)?)?;
        Ok(path)
    }

    /// Generate `WS_INFRA_<UPPER_NAME>_HOST|PORT|URL` environment variables.
    pub fn to_env_vars(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for (name, ep) in &self.services {
            let key = name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
                .collect::<String>();
            out.insert(format!("WS_INFRA_{}_HOST", key), ep.host.clone());
            out.insert(format!("WS_INFRA_{}_PORT", key), ep.port.to_string());
            out.insert(format!("WS_INFRA_{}_URL", key), ep.url.clone());
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServiceSpec {
    pub name: String,
    pub preset_kind: Option<String>,
    pub scope: ServiceScope,
    pub image: Option<String>,
    pub container_port: u16,
    pub preferred_host_port: u16,
    pub env: HashMap<String, String>,
    pub command: Vec<String>,
    pub data_mount_path: Option<String>,
    pub healthcheck_cmd: Option<String>,
    pub databases: Vec<String>,
    pub external_url: Option<String>,
    pub url_template: String,
}

impl ResolvedServiceSpec {
    pub fn format_url(&self, host: &str, port: u16) -> String {
        if let Some(ref ext) = self.external_url {
            return ext.clone();
        }
        self.url_template
            .replace("{host}", host)
            .replace("{port}", &port.to_string())
    }
}

struct PresetDefaults {
    kind: &'static str,
    image_repo: &'static str,
    default_tag: &'static str,
    tag_suffix: &'static str,
    port: u16,
    env: &'static [(&'static str, &'static str)],
    command: &'static [&'static str],
    data_mount: &'static str,
    healthcheck: Option<&'static str>,
    url_template: &'static str,
}

fn lookup_preset(name_or_preset: &str) -> Option<PresetDefaults> {
    match name_or_preset.trim().to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" | "pg" => Some(PresetDefaults {
            kind: "postgres",
            image_repo: "postgres",
            default_tag: "16-alpine",
            tag_suffix: "-alpine",
            port: 5432,
            env: &[
                ("POSTGRES_USER", "postgres"),
                ("POSTGRES_PASSWORD", "postgres"),
                ("POSTGRES_DB", "postgres"),
            ],
            command: &[],
            data_mount: "/var/lib/postgresql/data",
            healthcheck: Some("pg_isready -U postgres"),
            url_template: "postgresql://postgres:postgres@{host}:{port}/postgres",
        }),
        "redis" => Some(PresetDefaults {
            kind: "redis",
            image_repo: "redis",
            default_tag: "7-alpine",
            tag_suffix: "-alpine",
            port: 6379,
            env: &[],
            command: &[],
            data_mount: "/data",
            healthcheck: Some("redis-cli ping"),
            url_template: "redis://{host}:{port}",
        }),
        "minio" | "s3" => Some(PresetDefaults {
            kind: "minio",
            image_repo: "cgr.dev/chainguard/minio",
            default_tag: "latest",
            tag_suffix: "",
            port: 9000,
            env: &[
                ("MINIO_ROOT_USER", "minioadmin"),
                ("MINIO_ROOT_PASSWORD", "minioadmin"),
            ],
            command: &["server", "/data"],
            data_mount: "/data",
            healthcheck: None,
            url_template: "http://{host}:{port}",
        }),
        "mysql" => Some(PresetDefaults {
            kind: "mysql",
            image_repo: "mysql",
            default_tag: "8",
            tag_suffix: "",
            port: 3306,
            env: &[("MYSQL_ROOT_PASSWORD", "root")],
            command: &[],
            data_mount: "/var/lib/mysql",
            healthcheck: Some("mysqladmin ping -h 127.0.0.1 -uroot -proot --silent"),
            url_template: "mysql://root:root@{host}:{port}/mysql",
        }),
        "mongo" | "mongodb" => Some(PresetDefaults {
            kind: "mongo",
            image_repo: "mongo",
            default_tag: "7",
            tag_suffix: "",
            port: 27017,
            env: &[],
            command: &[],
            data_mount: "/data/db",
            healthcheck: None,
            url_template: "mongodb://{host}:{port}",
        }),
        _ => None,
    }
}

/// Resolve a service definition (with preset expansion and explicit overrides).
pub fn resolve_service_spec(
    name: &str,
    cfg: &InfraServiceConfig,
    default_scope: ServiceScope,
) -> Result<ResolvedServiceSpec> {
    let scope = ServiceScope::from_opt(cfg.scope.as_deref(), default_scope)?;

    let preset_key = cfg.preset.as_deref().unwrap_or(name);
    let preset = lookup_preset(preset_key);

    if cfg.external_url.is_none() && cfg.image.is_none() && preset.is_none() {
        return Err(WSError::Config(format!(
            "Service '{}' has no 'image', 'external_url', or known preset (postgres, redis, minio, mysql, mongo).",
            name
        )));
    }

    let mut env = HashMap::new();
    let mut command = Vec::new();
    let mut data_mount_path = None;
    let mut healthcheck_cmd = None;
    let mut default_port = 8080u16;
    let mut url_template = "http://{host}:{port}".to_string();
    let mut image = cfg.image.clone();
    let mut preset_kind = None;

    if let Some(p) = preset {
        preset_kind = Some(p.kind.to_string());
        default_port = p.port;
        url_template = p.url_template.to_string();
        data_mount_path = Some(p.data_mount.to_string());
        healthcheck_cmd = p.healthcheck.map(|s| s.to_string());
        command = p.command.iter().map(|s| (*s).to_string()).collect();
        for (k, v) in p.env {
            env.insert((*k).to_string(), (*v).to_string());
        }
        if image.is_none() && cfg.external_url.is_none() {
            let tag = match cfg.version.as_deref() {
                Some(v) if !v.trim().is_empty() => {
                    let v = v.trim();
                    if v.contains('-') || p.tag_suffix.is_empty() {
                        v.to_string()
                    } else {
                        format!("{}{}", v, p.tag_suffix)
                    }
                }
                _ => p.default_tag.to_string(),
            };
            image = Some(format!("{}:{}", p.image_repo, tag));
        }
    }

    for (k, v) in &cfg.env {
        env.insert(k.clone(), v.clone());
    }
    if let Some(ref hc) = cfg.healthcheck {
        healthcheck_cmd = Some(hc.clone());
    }

    let container_port = cfg.port.unwrap_or(default_port);

    Ok(ResolvedServiceSpec {
        name: name.to_string(),
        preset_kind,
        scope,
        image,
        container_port,
        preferred_host_port: container_port,
        env,
        command,
        data_mount_path,
        healthcheck_cmd,
        databases: cfg.databases.clone(),
        external_url: cfg.external_url.clone(),
        url_template,
    })
}

/// Resolve local `${INFRA_HOST/PORT/URL:<name>}` values without starting any containers.
pub fn resolve_local_infra_endpoint(
    name: &str,
    project_services: &HashMap<String, InfraServiceConfig>,
) -> Option<ResolvedInfraEndpoint> {
    let cfg = project_services.get(name);
    let preset = cfg
        .and_then(|c| c.preset.as_deref())
        .and_then(lookup_preset)
        .or_else(|| lookup_preset(name));

    if cfg.is_none() && preset.is_none() {
        return None;
    }

    let local_ov = cfg.and_then(|c| c.local.as_ref());
    let host = local_ov
        .and_then(|l| l.host.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port = local_ov
        .and_then(|l| l.port)
        .or_else(|| cfg.and_then(|c| c.port))
        .or_else(|| preset.as_ref().map(|p| p.port))
        .unwrap_or(8080);

    let url = if let Some(u) = local_ov.and_then(|l| l.url.clone()) {
        u
    } else if let Some(u) = cfg.and_then(|c| c.external_url.clone()) {
        u
    } else if let Some(p) = preset {
        p.url_template
            .replace("{host}", &host)
            .replace("{port}", &port.to_string())
    } else {
        format!("http://{}:{}", host, port)
    };

    Some(ResolvedInfraEndpoint {
        scope: "local".to_string(),
        host,
        port,
        url,
        container: None,
    })
}

/// Merge project-declared services and worker-wide services with precedence:
/// workspace > project > worker-wide.
pub fn merge_scoped_services(
    project_services: &HashMap<String, InfraServiceConfig>,
    worker_services: &HashMap<String, InfraServiceConfig>,
) -> Result<Vec<ResolvedServiceSpec>> {
    let mut resolved_map: HashMap<String, ResolvedServiceSpec> = HashMap::new();

    // 1. Start with all worker-wide services
    for (name, w_cfg) in worker_services {
        let mut cfg = w_cfg.clone();
        cfg.scope = Some("worker".to_string());
        let spec = resolve_service_spec(name, &cfg, ServiceScope::Worker)?;
        resolved_map.insert(name.clone(), spec);
    }

    // 2. Apply project/workspace services (more-specific scope wins)
    for (name, p_cfg) in project_services {
        let scope = ServiceScope::from_opt(p_cfg.scope.as_deref(), ServiceScope::Workspace)?;
        if scope == ServiceScope::Worker {
            // Explicitly requests the worker-wide service
            if let Some(existing) = resolved_map.get_mut(name) {
                // Merge any project-requested databases onto the worker-wide service
                for db in &p_cfg.databases {
                    if !existing.databases.contains(db) {
                        existing.databases.push(db.clone());
                    }
                }
            } else {
                return Err(WSError::Worker(format!(
                    "Project requires worker-wide service '{}', but it is not configured on this worker. Add it with: ws worker service add {} -w <worker>",
                    name, name
                )));
            }
        } else {
            let spec = resolve_service_spec(name, p_cfg, ServiceScope::Workspace)?;
            resolved_map.insert(name.clone(), spec);
        }
    }

    let mut list: Vec<ResolvedServiceSpec> = resolved_map.into_values().collect();
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(list)
}

pub fn service_container_name(
    scope: ServiceScope,
    project_name: &str,
    ws_name: &str,
    service_name: &str,
) -> String {
    let s = sanitize_container_slug(service_name);
    match scope {
        ServiceScope::Worker => format!("ws-svc-global-{}", s),
        ServiceScope::Project => {
            format!("ws-svc-{}-{}", sanitize_container_slug(project_name), s)
        }
        ServiceScope::Workspace => format!(
            "ws-svc-{}-{}-{}",
            sanitize_container_slug(project_name),
            sanitize_container_slug(ws_name),
            s
        ),
    }
}

/// Build a shell script executed on the worker to ensure a service container is running,
/// wait for readiness, create any configured `databases:`, and emit `WS_SVC_PORT=<port>`.
pub fn build_service_ensure_script(
    runtime: &str,
    spec: &ResolvedServiceSpec,
    cname: &str,
    data_dir_expr: Option<&str>,
    project_name: &str,
    ws_name: &str,
) -> String {
    let rt = shell_escape(runtime);
    let cname_esc = shell_escape(cname);
    let image = spec.image.as_deref().unwrap_or("alpine:latest");

    // Pick host port: worker-wide tries preferred_host_port first; project/workspace starts +10
    // to avoid colliding with worker-wide defaults.
    let start_port = match spec.scope {
        ServiceScope::Worker => spec.preferred_host_port,
        ServiceScope::Project | ServiceScope::Workspace => {
            spec.preferred_host_port.saturating_add(10)
        }
    };

    let mut run_args = vec![
        rt.clone(),
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        cname_esc.clone(),
        "--label".to_string(),
        "ws.managed=true".to_string(),
        "--label".to_string(),
        "ws.service=true".to_string(),
        "--label".to_string(),
        shell_escape(&format!("ws.service_scope={}", spec.scope.as_str())),
        "--label".to_string(),
        shell_escape(&format!("ws.service_name={}", spec.name)),
        "--label".to_string(),
        "\"ws.service_port=$HOST_PORT\"".to_string(),
    ];

    if spec.scope == ServiceScope::Worker {
        run_args.push("--restart".to_string());
        run_args.push("unless-stopped".to_string());
    }
    if spec.scope != ServiceScope::Worker {
        run_args.push("--label".to_string());
        run_args.push(shell_escape(&format!("ws.project={}", project_name)));
    }
    if spec.scope == ServiceScope::Workspace {
        run_args.push("--label".to_string());
        run_args.push(shell_escape(&format!("ws.workspace={}", ws_name)));
    }

    run_args.push("-p".to_string());
    run_args.push(format!("\"127.0.0.1:$HOST_PORT:{}\"", spec.container_port));

    if let (Some(data_dir), Some(mount_dest)) = (data_dir_expr, spec.data_mount_path.as_deref()) {
        run_args.push("-v".to_string());
        run_args.push(format!("\"{}:{}\"", data_dir, mount_dest));
    }

    for (k, v) in &spec.env {
        run_args.push("-e".to_string());
        run_args.push(shell_escape(&format!("{}={}", k, v)));
    }

    run_args.push(shell_escape(image));
    for arg in &spec.command {
        run_args.push(shell_escape(arg));
    }

    let mkdir_part = match data_dir_expr {
        Some(d) if spec.preset_kind.as_deref() == Some("minio") => {
            format!("mkdir -p {} && chmod 777 {} 2>/dev/null || true; ", d, d)
        }
        Some(d) => format!("mkdir -p {}; ", d),
        None => String::new(),
    };

    let readiness_part = if let Some(ref hc) = spec.healthcheck_cmd {
        format!(
            "for i in $(seq 1 30); do \
               if {rt} exec {cname} sh -c {hc} >/dev/null 2>&1; then break; fi; \
               sleep 1; \
             done",
            rt = rt,
            cname = cname_esc,
            hc = shell_escape(hc),
        )
    } else {
        "for i in $(seq 1 30); do \
           if (echo >/dev/tcp/127.0.0.1/$HOST_PORT) >/dev/null 2>&1; then break; fi; \
           sleep 1; \
         done"
            .to_string()
    };

    let db_init_part = build_databases_init_snippet(runtime, cname, spec, ws_name);

    // Pure POSIX/bash free-port probe using `ss` (fallback `/dev/tcp`)
    format!(
        "set -e; \
         RUNNING=$({rt} inspect -f '{{{{.State.Running}}}}' {cname} 2>/dev/null || true); \
         if [ \"$RUNNING\" = \"true\" ]; then \
           HOST_PORT=$({rt} inspect -f '{{{{index .Config.Labels \"ws.service_port\"}}}}' {cname} 2>/dev/null || true); \
           if [ -z \"$HOST_PORT\" ]; then HOST_PORT={start_port}; fi; \
         else \
           {rt} rm -f {cname} >/dev/null 2>&1 || true; \
           HOST_PORT={start_port}; \
           while (ss -ltn 2>/dev/null | grep -q \":$HOST_PORT \") || (timeout 0.2 bash -c \"echo >/dev/tcp/127.0.0.1/$HOST_PORT\" >/dev/null 2>&1); do \
             HOST_PORT=$((HOST_PORT + 1)); \
           done; \
           {mkdir_part}{run_cmd} >/dev/null; \
           {readiness_part}; \
         fi; \
         {db_init_part}\
         echo \"WS_SVC_PORT=$HOST_PORT\"",
        rt = rt,
        cname = cname_esc,
        start_port = start_port,
        mkdir_part = mkdir_part,
        run_cmd = run_args.join(" "),
        readiness_part = readiness_part,
        db_init_part = db_init_part,
    )
}

fn build_databases_init_snippet(
    runtime: &str,
    cname: &str,
    spec: &ResolvedServiceSpec,
    ws_name: &str,
) -> String {
    if spec.databases.is_empty() {
        return String::new();
    }
    let rt = shell_escape(runtime);
    let cname_esc = shell_escape(cname);
    let mut cmds = Vec::new();

    for raw_db in &spec.databases {
        let db = raw_db.replace("${WORKSPACE_NAME}", ws_name);
        let safe_db: String = db
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if safe_db.is_empty() {
            continue;
        }
        match spec.preset_kind.as_deref() {
            Some("postgres") => {
                let user = spec
                    .env
                    .get("POSTGRES_USER")
                    .map(|s| s.as_str())
                    .unwrap_or("postgres");
                let sql_check = format!(
                    "psql -U {} -d postgres -tAc \"SELECT 1 FROM pg_database WHERE datname='{}'\" | grep -q 1 || createdb -U {} {}",
                    shell_escape(user),
                    safe_db,
                    shell_escape(user),
                    shell_escape(&safe_db)
                );
                cmds.push(format!(
                    "{rt} exec {cname} sh -c {cmd} >/dev/null 2>&1 || true; ",
                    rt = rt,
                    cname = cname_esc,
                    cmd = shell_escape(&sql_check)
                ));
            }
            Some("mysql") => {
                let pass = spec
                    .env
                    .get("MYSQL_ROOT_PASSWORD")
                    .map(|s| s.as_str())
                    .unwrap_or("root");
                let sql = format!(
                    "mysql -uroot -p{} -e \"CREATE DATABASE IF NOT EXISTS \\`{}\\`;\"",
                    shell_escape(pass),
                    safe_db
                );
                cmds.push(format!(
                    "{rt} exec {cname} sh -c {cmd} >/dev/null 2>&1 || true; ",
                    rt = rt,
                    cname = cname_esc,
                    cmd = shell_escape(&sql)
                ));
            }
            _ => {}
        }
    }

    cmds.join("")
}

pub fn parse_bound_port_from_output(stdout: &str) -> Option<u16> {
    for line in stdout.lines().rev() {
        if let Some(rest) = line.trim().strip_prefix("WS_SVC_PORT=") {
            if let Ok(p) = rest.trim().parse::<u16>() {
                return Some(p);
            }
        }
    }
    None
}

/// Remove ONLY workspace-scoped service containers for `(project_name, ws_name)`.
pub fn build_workspace_services_cleanup_cmd(
    runtime: &str,
    project_name: &str,
    ws_name: &str,
) -> String {
    let rt = shell_escape(runtime);
    format!(
        "IDS=$({rt} ps -aq --filter label=ws.service=true --filter label=ws.service_scope=workspace --filter {pf} --filter {wf} 2>/dev/null || true); \
         if [ -n \"$IDS\" ]; then {rt} rm -f $IDS >/dev/null 2>&1 || true; fi",
        rt = rt,
        pf = shell_escape(&format!("label=ws.project={}", project_name)),
        wf = shell_escape(&format!("label=ws.workspace={}", ws_name)),
    )
}

/// Parse an external URL to extract host & port for `ResolvedInfraEndpoint`.
pub fn parse_external_url_host_port(url: &str, fallback_port: u16) -> (String, u16) {
    let without_scheme = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_port = authority.rsplit_once('@').map(|(_, r)| r).unwrap_or(authority);
    if let Some((h, p_str)) = host_port.rsplit_once(':') {
        if let Ok(p) = p_str.parse::<u16>() {
            return (h.to_string(), p);
        }
    }
    (host_port.to_string(), fallback_port)
}

// ==================== Local Worker-Wide Service Management ====================

pub fn local_worker_service_add(name: &str, cfg: InfraServiceConfig, start_now: bool) -> Result<ResolvedInfraEndpoint> {
    let spec = resolve_service_spec(name, &cfg, ServiceScope::Worker)?;
    let host_cfg_path = worker_host_config_path()?;
    let mut host_cfg = load_worker_host_config(&host_cfg_path)?;
    host_cfg.services.insert(name.to_string(), cfg);
    save_worker_host_config(&host_cfg_path, &host_cfg)?;

    if let Some(ref ext_url) = spec.external_url {
        let (host, port) = parse_external_url_host_port(ext_url, spec.container_port);
        return Ok(ResolvedInfraEndpoint {
            scope: "worker".to_string(),
            host,
            port,
            url: ext_url.clone(),
            container: None,
        });
    }

    if start_now {
        local_worker_service_start(name)
    } else {
        Ok(ResolvedInfraEndpoint {
            scope: "worker".to_string(),
            host: "127.0.0.1".to_string(),
            port: spec.preferred_host_port,
            url: spec.format_url("127.0.0.1", spec.preferred_host_port),
            container: Some(service_container_name(ServiceScope::Worker, "", "", name)),
        })
    }
}

pub fn local_worker_service_start(name: &str) -> Result<ResolvedInfraEndpoint> {
    let host_cfg_path = worker_host_config_path()?;
    let host_cfg = load_worker_host_config(&host_cfg_path)?;
    let svc_cfg = host_cfg.services.get(name).ok_or_else(|| {
        WSError::Worker(format!(
            "Worker-wide service '{}' is not registered on this machine.",
            name
        ))
    })?;
    let spec = resolve_service_spec(name, svc_cfg, ServiceScope::Worker)?;
    if let Some(ref ext_url) = spec.external_url {
        let (host, port) = parse_external_url_host_port(ext_url, spec.container_port);
        return Ok(ResolvedInfraEndpoint {
            scope: "worker".to_string(),
            host,
            port,
            url: ext_url.clone(),
            container: None,
        });
    }

    let runtime = host_cfg
        .container_runtime
        .clone()
        .or_else(|| detect_local_container_runtime(None).ok())
        .ok_or_else(|| {
            WSError::Worker("No container runtime (docker/podman) configured on this worker.".to_string())
        })?;

    let cname = service_container_name(ServiceScope::Worker, "", "", name);
    let data_dir = expand_tilde(&host_cfg.allowed_root)
        .join(".ws-services")
        .join(sanitize_container_slug(name))
        .join("data");
    let data_dir_str = shell_escape(&data_dir.to_string_lossy());
    let script = build_service_ensure_script(&runtime, &spec, &cname, Some(&data_dir_str), "", "");

    let output = Command::new("bash").arg("-c").arg(&script).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(WSError::Worker(format!(
            "Failed to start worker service '{}': {}",
            name,
            stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let bound_port = parse_bound_port_from_output(&stdout).unwrap_or(spec.preferred_host_port);
    Ok(ResolvedInfraEndpoint {
        scope: "worker".to_string(),
        host: "127.0.0.1".to_string(),
        port: bound_port,
        url: spec.format_url("127.0.0.1", bound_port),
        container: Some(cname),
    })
}

pub fn local_worker_service_stop(name: &str) -> Result<()> {
    let host_cfg_path = worker_host_config_path()?;
    let host_cfg = load_worker_host_config(&host_cfg_path)?;
    let runtime = host_cfg
        .container_runtime
        .clone()
        .or_else(|| detect_local_container_runtime(None).ok())
        .unwrap_or_else(|| "docker".to_string());
    let cname = service_container_name(ServiceScope::Worker, "", "", name);
    let _ = Command::new(&runtime).args(["rm", "-f", &cname]).output();
    Ok(())
}

pub fn local_worker_service_remove(name: &str) -> Result<bool> {
    let _ = local_worker_service_stop(name);
    let host_cfg_path = worker_host_config_path()?;
    let mut host_cfg = load_worker_host_config(&host_cfg_path)?;
    let removed = host_cfg.services.remove(name).is_some();
    if removed {
        save_worker_host_config(&host_cfg_path, &host_cfg)?;
    }
    Ok(removed)
}

#[derive(Debug, Clone)]
pub struct WorkerServiceStatusRow {
    pub name: String,
    pub image_or_url: String,
    pub status: String,
    pub port: String,
    pub container: String,
}

pub fn local_worker_service_list() -> Result<Vec<WorkerServiceStatusRow>> {
    let host_cfg_path = worker_host_config_path()?;
    let host_cfg = load_worker_host_config(&host_cfg_path)?;
    let runtime = host_cfg
        .container_runtime
        .clone()
        .or_else(|| detect_local_container_runtime(None).ok())
        .unwrap_or_else(|| "docker".to_string());

    let mut names: Vec<String> = host_cfg.services.keys().cloned().collect();
    names.sort();
    let mut rows = Vec::new();
    for name in names {
        let cfg = &host_cfg.services[&name];
        let spec = match resolve_service_spec(&name, cfg, ServiceScope::Worker) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if let Some(ref ext) = spec.external_url {
            let (_, port) = parse_external_url_host_port(ext, spec.container_port);
            rows.push(WorkerServiceStatusRow {
                name,
                image_or_url: ext.clone(),
                status: "external".to_string(),
                port: port.to_string(),
                container: "-".to_string(),
            });
            continue;
        }
        let cname = service_container_name(ServiceScope::Worker, "", "", &name);
        let running = Command::new(&runtime)
            .args(["inspect", "-f", "{{.State.Running}}", &cname])
            .output()
            .ok()
            .is_some_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true");
        let bound_port = if running {
            Command::new(&runtime)
                .args([
                    "inspect",
                    "-f",
                    "{{index .Config.Labels \"ws.service_port\"}}",
                    &cname,
                ])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| spec.preferred_host_port.to_string())
        } else {
            spec.preferred_host_port.to_string()
        };
        rows.push(WorkerServiceStatusRow {
            name,
            image_or_url: spec.image.unwrap_or_default(),
            status: if running { "running" } else { "stopped" }.to_string(),
            port: bound_port,
            container: cname,
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::LocalInfraOverride;

    #[test]
    fn test_preset_expansion_and_overrides() {
        let pg_cfg = InfraServiceConfig {
            preset: Some("postgres".to_string()),
            version: Some("17".to_string()),
            databases: vec!["app_${WORKSPACE_NAME}".to_string()],
            ..Default::default()
        };
        let spec = resolve_service_spec("postgres", &pg_cfg, ServiceScope::Workspace).unwrap();
        assert_eq!(spec.image.as_deref(), Some("postgres:17-alpine"));
        assert_eq!(spec.container_port, 5432);
        assert_eq!(
            spec.format_url("127.0.0.1", 5442),
            "postgresql://postgres:postgres@127.0.0.1:5442/postgres"
        );

        let redis_cfg = InfraServiceConfig::default();
        let rspec = resolve_service_spec("redis", &redis_cfg, ServiceScope::Worker).unwrap();
        assert_eq!(rspec.image.as_deref(), Some("redis:7-alpine"));
        assert_eq!(rspec.container_port, 6379);
    }

    #[test]
    fn test_scope_precedence_workspace_over_worker() {
        let mut worker_svcs = HashMap::new();
        worker_svcs.insert("postgres".to_string(), InfraServiceConfig::default());
        worker_svcs.insert("redis".to_string(), InfraServiceConfig::default());

        let mut proj_svcs = HashMap::new();
        proj_svcs.insert(
            "postgres".to_string(),
            InfraServiceConfig {
                scope: Some("workspace".to_string()),
                version: Some("15".to_string()),
                ..Default::default()
            },
        );

        let merged = merge_scoped_services(&proj_svcs, &worker_svcs).unwrap();
        let pg = merged.iter().find(|s| s.name == "postgres").unwrap();
        let redis = merged.iter().find(|s| s.name == "redis").unwrap();

        assert_eq!(pg.scope, ServiceScope::Workspace);
        assert_eq!(pg.image.as_deref(), Some("postgres:15-alpine"));
        assert_eq!(redis.scope, ServiceScope::Worker);
    }

    #[test]
    fn test_local_infra_endpoint_defaults_and_override() {
        let mut proj_svcs = HashMap::new();
        proj_svcs.insert(
            "postgres".to_string(),
            InfraServiceConfig {
                local: Some(LocalInfraOverride {
                    host: Some("localhost".to_string()),
                    port: Some(5433),
                    url: None,
                }),
                ..Default::default()
            },
        );
        let pg = resolve_local_infra_endpoint("postgres", &proj_svcs).unwrap();
        assert_eq!(pg.host, "localhost");
        assert_eq!(pg.port, 5433);
        assert_eq!(pg.url, "postgresql://postgres:postgres@localhost:5433/postgres");

        // Built-in preset even when not listed in ws-project.yml
        let redis = resolve_local_infra_endpoint("redis", &proj_svcs).unwrap();
        assert_eq!(redis.host, "127.0.0.1");
        assert_eq!(redis.port, 6379);
        assert_eq!(redis.url, "redis://127.0.0.1:6379");
    }

    #[test]
    fn test_workspace_cleanup_filters_workspace_scope_only() {
        let cmd = build_workspace_services_cleanup_cmd("docker", "myproj", "feat");
        assert!(cmd.contains("label=ws.service_scope=workspace"));
        assert!(cmd.contains("label=ws.project=myproj"));
        assert!(cmd.contains("label=ws.workspace=feat"));
    }
}
