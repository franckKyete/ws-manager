use std::collections::{BTreeMap, HashMap};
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

pub const BUILTIN_SERVICES_YAML: &str = include_str!("builtin-services.yml");
pub const USER_SERVICES_CATALOG_FILENAME: &str = "services.yml";
pub const PROJECT_SERVICES_CATALOG_REL_PATH: &str = ".ws/services.yml";
pub const INFRA_REGISTRY_REL_PATH: &str = ".ws/infra.json";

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
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect::<String>();
            out.insert(format!("WS_INFRA_{}_HOST", key), ep.host.clone());
            out.insert(format!("WS_INFRA_{}_PORT", key), ep.port.to_string());
            out.insert(format!("WS_INFRA_{}_URL", key), ep.url.clone());
        }
        out
    }
}

// ==================== Declarative Service Catalog ====================

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServiceCatalogEntry {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_mount: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_db_cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
}

impl ServiceCatalogEntry {
    fn merge_override(&mut self, ov: ServiceCatalogEntry) {
        if !ov.aliases.is_empty() {
            self.aliases = ov.aliases;
        }
        if ov.image.is_some() {
            self.image = ov.image;
        }
        if ov.image_repo.is_some() {
            self.image_repo = ov.image_repo;
        }
        if ov.default_tag.is_some() {
            self.default_tag = ov.default_tag;
        }
        if ov.tag_suffix.is_some() {
            self.tag_suffix = ov.tag_suffix;
        }
        if ov.port.is_some() {
            self.port = ov.port;
        }
        if !ov.ports.is_empty() {
            self.ports = ov.ports;
        }
        for (k, v) in ov.env {
            self.env.insert(k, v);
        }
        if !ov.command.is_empty() {
            self.command = ov.command;
        }
        if !ov.volumes.is_empty() {
            self.volumes = ov.volumes;
        }
        if ov.data_mount.is_some() {
            self.data_mount = ov.data_mount;
        }
        if ov.data_dir_mode.is_some() {
            self.data_dir_mode = ov.data_dir_mode;
        }
        if ov.healthcheck.is_some() {
            self.healthcheck = ov.healthcheck;
        }
        if ov.url_template.is_some() {
            self.url_template = ov.url_template;
        }
        if ov.init_db_cmd.is_some() {
            self.init_db_cmd = ov.init_db_cmd;
        }
        if !ov.extra_args.is_empty() {
            self.extra_args = ov.extra_args;
        }
    }

    pub fn resolve_image(&self, version: Option<&str>) -> Option<String> {
        if let Some(ref img) = self.image {
            return Some(img.clone());
        }
        let repo = self.image_repo.as_deref()?;
        let suffix = self.tag_suffix.as_deref().unwrap_or("");
        let tag = match version {
            Some(v) if !v.trim().is_empty() => {
                let v = v.trim();
                if v.contains('-') || suffix.is_empty() {
                    v.to_string()
                } else {
                    format!("{}{}", v, suffix)
                }
            }
            _ => self
                .default_tag
                .clone()
                .unwrap_or_else(|| "latest".to_string()),
        };
        Some(format!("{}:{}", repo, tag))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ServiceCatalog {
    pub entries: BTreeMap<String, ServiceCatalogEntry>,
    pub sources: HashMap<String, String>,
}

impl ServiceCatalog {
    pub fn from_builtin() -> Self {
        let mut cat = Self::default();
        if let Ok(parsed) =
            serde_yaml::from_str::<BTreeMap<String, ServiceCatalogEntry>>(BUILTIN_SERVICES_YAML)
        {
            for (k, v) in parsed {
                let key = k.trim().to_ascii_lowercase();
                cat.entries.insert(key.clone(), v);
                cat.sources.insert(key, "builtin".to_string());
            }
        }
        cat
    }

    pub fn merge_yaml_str(&mut self, yaml: &str, source_label: &str) -> Result<()> {
        let parsed: BTreeMap<String, ServiceCatalogEntry> =
            serde_yaml::from_str(yaml).map_err(|e| {
                WSError::Config(format!(
                    "Failed to parse service catalog ({}): {}",
                    source_label, e
                ))
            })?;
        for (raw_key, entry) in parsed {
            let key = raw_key.trim().to_ascii_lowercase();
            if let Some(existing) = self.entries.get_mut(&key) {
                existing.merge_override(entry);
                let prev = self
                    .sources
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| "builtin".to_string());
                if !prev.contains(source_label) {
                    self.sources
                        .insert(key, format!("{}+{}", prev, source_label));
                }
            } else {
                self.entries.insert(key.clone(), entry);
                self.sources.insert(key, source_label.to_string());
            }
        }
        Ok(())
    }

    pub fn lookup(&self, name_or_preset: &str) -> Option<(&str, &ServiceCatalogEntry)> {
        let needle = name_or_preset.trim().to_ascii_lowercase();
        if let Some((k, v)) = self.entries.get_key_value(&needle) {
            return Some((k.as_str(), v));
        }
        for (k, v) in &self.entries {
            if v.aliases
                .iter()
                .any(|a| a.trim().eq_ignore_ascii_case(&needle))
            {
                return Some((k.as_str(), v));
            }
        }
        None
    }

    pub fn known_names(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }
}

pub fn user_services_catalog_path() -> Result<PathBuf> {
    let base = dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .ok_or_else(|| WSError::Config("Could not determine user config directory".to_string()))?;
    Ok(base.join("ws").join(USER_SERVICES_CATALOG_FILENAME))
}

pub fn load_service_catalog(project_root: Option<&Path>) -> ServiceCatalog {
    let mut catalog = ServiceCatalog::from_builtin();
    if let Ok(user_path) = user_services_catalog_path() {
        if user_path.is_file() {
            if let Ok(content) = fs::read_to_string(&user_path) {
                let _ = catalog.merge_yaml_str(&content, "user");
            }
        }
    }
    if let Some(pr) = project_root {
        let proj_path = pr.join(PROJECT_SERVICES_CATALOG_REL_PATH);
        if proj_path.is_file() {
            if let Ok(content) = fs::read_to_string(&proj_path) {
                let _ = catalog.merge_yaml_str(&content, "project");
            }
        }
    }
    catalog
}

/// Write the embedded built-in service catalog to `~/.config/ws/services.yml` so users can
/// inspect and customize any Docker service definition without rebuilding `ws`.
pub fn write_default_user_catalog(overwrite: bool) -> Result<PathBuf> {
    let path = user_services_catalog_path()?;
    if path.exists() && !overwrite {
        return Err(WSError::Config(format!(
            "Service catalog '{}' already exists. Pass --force to overwrite it.",
            path.display()
        )));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, BUILTIN_SERVICES_YAML)?;
    Ok(path)
}

#[derive(Debug, Clone)]
pub struct ServiceCatalogRow {
    pub name: String,
    pub source: String,
    pub image: String,
    pub ports: String,
}

pub fn list_catalog_rows(project_root: Option<&Path>) -> Vec<ServiceCatalogRow> {
    let catalog = load_service_catalog(project_root);
    let mut rows = Vec::new();
    for (name, entry) in &catalog.entries {
        let image = entry
            .resolve_image(None)
            .unwrap_or_else(|| "-".to_string());
        let mut ports_parts = Vec::new();
        if let Some(p) = entry.port {
            ports_parts.push(p.to_string());
        }
        for raw in &entry.ports {
            if let Some(pm) = parse_port_mapping(raw) {
                if Some(pm.container_port) != entry.port || pm.host_port != pm.container_port {
                    ports_parts.push(if pm.host_port == pm.container_port {
                        pm.host_port.to_string()
                    } else {
                        format!("{}:{}", pm.host_port, pm.container_port)
                    });
                }
            }
        }
        rows.push(ServiceCatalogRow {
            name: name.clone(),
            source: catalog
                .sources
                .get(name)
                .cloned()
                .unwrap_or_else(|| "builtin".to_string()),
            image,
            ports: if ports_parts.is_empty() {
                "-".to_string()
            } else {
                ports_parts.join(", ")
            },
        });
    }
    rows
}

// ==================== Port Mapping & Spec Resolution ====================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMapping {
    pub bind_host: String,
    pub host_port: u16,
    pub container_port: u16,
}

/// Parse `"8025"`, `"8025:8025"`, `"127.0.0.1:8025:8025"`, or `"0.0.0.0:8025:8025"`.
pub fn parse_port_mapping(raw: &str) -> Option<PortMapping> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> = trimmed.split(':').collect();
    match parts.as_slice() {
        [single] => {
            let p = single.parse::<u16>().ok()?;
            Some(PortMapping {
                bind_host: "127.0.0.1".to_string(),
                host_port: p,
                container_port: p,
            })
        }
        [host_p, cont_p] => Some(PortMapping {
            bind_host: "127.0.0.1".to_string(),
            host_port: host_p.parse::<u16>().ok()?,
            container_port: cont_p.parse::<u16>().ok()?,
        }),
        [bind_h, host_p, cont_p] => Some(PortMapping {
            bind_host: if bind_h.is_empty() {
                "127.0.0.1".to_string()
            } else {
                (*bind_h).to_string()
            },
            host_port: host_p.parse::<u16>().ok()?,
            container_port: cont_p.parse::<u16>().ok()?,
        }),
        _ => None,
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
    pub extra_ports: Vec<PortMapping>,
    pub env: HashMap<String, String>,
    pub command: Vec<String>,
    pub volumes: Vec<String>,
    pub data_mount_path: Option<String>,
    pub data_dir_mode: Option<String>,
    pub healthcheck_cmd: Option<String>,
    pub init_db_cmd: Option<String>,
    pub extra_args: Vec<String>,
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

/// Resolve a service definition using the default merged catalog (`builtin` + `~/.config/ws/services.yml`).
pub fn resolve_service_spec(
    name: &str,
    cfg: &InfraServiceConfig,
    default_scope: ServiceScope,
) -> Result<ResolvedServiceSpec> {
    let catalog = load_service_catalog(None);
    resolve_service_spec_with_catalog(name, cfg, default_scope, &catalog)
}

/// Resolve a service definition against an explicit `ServiceCatalog`.
pub fn resolve_service_spec_with_catalog(
    name: &str,
    cfg: &InfraServiceConfig,
    default_scope: ServiceScope,
    catalog: &ServiceCatalog,
) -> Result<ResolvedServiceSpec> {
    let scope = ServiceScope::from_opt(cfg.scope.as_deref(), default_scope)?;

    let preset_key = cfg.preset.as_deref().unwrap_or(name);
    let catalog_hit = catalog.lookup(preset_key);

    if cfg.external_url.is_none() && cfg.image.is_none() && catalog_hit.is_none() {
        return Err(WSError::Config(format!(
            "Service '{}' has no 'image', 'external_url', or known catalog preset ({}).",
            name,
            catalog.known_names().join(", ")
        )));
    }

    let mut env = HashMap::new();
    let mut command = Vec::new();
    let mut volumes = Vec::new();
    let mut extra_ports_raw = Vec::new();
    let mut extra_args = Vec::new();
    let mut data_mount_path = None;
    let mut data_dir_mode = None;
    let mut healthcheck_cmd = None;
    let mut init_db_cmd = None;
    let mut default_port = 8080u16;
    let mut url_template = "http://{host}:{port}".to_string();
    let mut image = cfg.image.clone();
    let mut preset_kind = None;

    if let Some((kind, entry)) = catalog_hit {
        preset_kind = Some(kind.to_string());
        if let Some(p) = entry.port {
            default_port = p;
        }
        if let Some(ref tpl) = entry.url_template {
            url_template = tpl.clone();
        }
        data_mount_path = entry.data_mount.clone();
        data_dir_mode = entry.data_dir_mode.clone();
        healthcheck_cmd = entry.healthcheck.clone();
        init_db_cmd = entry.init_db_cmd.clone();
        command = entry.command.clone();
        volumes = entry.volumes.clone();
        extra_ports_raw = entry.ports.clone();
        extra_args = entry.extra_args.clone();
        for (k, v) in &entry.env {
            env.insert(k.clone(), v.clone());
        }
        if image.is_none() && cfg.external_url.is_none() {
            image = entry.resolve_image(cfg.version.as_deref());
        }
    }

    // Apply explicit overrides from `cfg`
    for (k, v) in &cfg.env {
        env.insert(k.clone(), v.clone());
    }
    if !cfg.command.is_empty() {
        command = cfg.command.clone();
    }
    if !cfg.volumes.is_empty() {
        volumes = cfg.volumes.clone();
    }
    if !cfg.ports.is_empty() {
        extra_ports_raw = cfg.ports.clone();
    }
    if !cfg.extra_args.is_empty() {
        extra_args = cfg.extra_args.clone();
    }
    if let Some(ref dm) = cfg.data_mount {
        data_mount_path = Some(dm.clone());
    }
    if let Some(ref mode) = cfg.data_dir_mode {
        data_dir_mode = Some(mode.clone());
    }
    if let Some(ref hc) = cfg.healthcheck {
        healthcheck_cmd = Some(hc.clone());
    }
    if let Some(ref tpl) = cfg.url_template {
        url_template = tpl.clone();
    }
    if let Some(ref idb) = cfg.init_db_cmd {
        init_db_cmd = Some(idb.clone());
    }

    let container_port = cfg.port.unwrap_or(default_port);

    // Parse extra ports, skipping any entry that duplicates the primary container_port
    let mut extra_ports = Vec::new();
    for raw in &extra_ports_raw {
        if let Some(pm) = parse_port_mapping(raw) {
            if pm.container_port != container_port {
                extra_ports.push(pm);
            }
        }
    }

    Ok(ResolvedServiceSpec {
        name: name.to_string(),
        preset_kind,
        scope,
        image,
        container_port,
        preferred_host_port: container_port,
        extra_ports,
        env,
        command,
        volumes,
        data_mount_path,
        data_dir_mode,
        healthcheck_cmd,
        init_db_cmd,
        extra_args,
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
    let catalog = load_service_catalog(None);
    let cfg = project_services.get(name);
    let catalog_entry = cfg
        .and_then(|c| c.preset.as_deref())
        .and_then(|k| catalog.lookup(k))
        .or_else(|| catalog.lookup(name))
        .map(|(_, e)| e);

    if cfg.is_none() && catalog_entry.is_none() {
        return None;
    }

    let local_ov = cfg.and_then(|c| c.local.as_ref());
    let host = local_ov
        .and_then(|l| l.host.clone())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let port = local_ov
        .and_then(|l| l.port)
        .or_else(|| cfg.and_then(|c| c.port))
        .or_else(|| catalog_entry.and_then(|e| e.port))
        .unwrap_or(8080);

    let url = if let Some(u) = local_ov.and_then(|l| l.url.clone()) {
        u
    } else if let Some(u) = cfg.and_then(|c| c.external_url.clone()) {
        u
    } else if let Some(tpl) = cfg
        .and_then(|c| c.url_template.as_deref())
        .or_else(|| catalog_entry.and_then(|e| e.url_template.as_deref()))
    {
        tpl.replace("{host}", &host)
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
    let catalog = load_service_catalog(None);
    let mut resolved_map: HashMap<String, ResolvedServiceSpec> = HashMap::new();

    // 1. Start with all worker-wide services
    for (name, w_cfg) in worker_services {
        let mut cfg = w_cfg.clone();
        cfg.scope = Some("worker".to_string());
        let spec = resolve_service_spec_with_catalog(name, &cfg, ServiceScope::Worker, &catalog)?;
        resolved_map.insert(name.clone(), spec);
    }

    // 2. Apply project/workspace services (more-specific scope wins)
    for (name, p_cfg) in project_services {
        let scope = ServiceScope::from_opt(p_cfg.scope.as_deref(), ServiceScope::Workspace)?;
        if scope == ServiceScope::Worker {
            if let Some(existing) = resolved_map.get_mut(name) {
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
            let spec =
                resolve_service_spec_with_catalog(name, p_cfg, ServiceScope::Workspace, &catalog)?;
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

/// Build a shell script executed on the worker/local host to ensure a service container is running,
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

    let start_port = match spec.scope {
        ServiceScope::Worker => spec.preferred_host_port,
        ServiceScope::Project | ServiceScope::Workspace => {
            spec.preferred_host_port.saturating_add(10)
        }
    };

    // Probe any extra ports (e.g. Mailpit 8025, MinIO Console 9001)
    let mut extra_port_probes = String::new();
    let mut extra_port_label_vars = Vec::new();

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

    for (idx, pm) in spec.extra_ports.iter().enumerate() {
        let var_name = format!("EXTRA_PORT_{}", idx);
        let ep_start = match spec.scope {
            ServiceScope::Worker => pm.host_port,
            ServiceScope::Project | ServiceScope::Workspace => pm.host_port.saturating_add(10),
        };
        extra_port_probes.push_str(&format!(
            "{var}={ep_start}; \
             while [ \"${var}\" = \"$HOST_PORT\" ] || (ss -ltn 2>/dev/null | grep -q \":${var} \") || (timeout 0.2 bash -c \"echo >/dev/tcp/127.0.0.1/${var}\" >/dev/null 2>&1); do \
               {var}=$(({var} + 1)); \
             done; ",
            var = var_name,
            ep_start = ep_start,
        ));
        run_args.push("-p".to_string());
        run_args.push(format!(
            "\"{}:${}:{}\"",
            pm.bind_host, var_name, pm.container_port
        ));
        extra_port_label_vars.push(format!("${}", var_name));
    }

    if !extra_port_label_vars.is_empty() {
        run_args.push("--label".to_string());
        run_args.push(format!(
            "\"ws.service_extra_ports={}\"",
            extra_port_label_vars.join(",")
        ));
    }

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

    for vol in &spec.volumes {
        run_args.push("-v".to_string());
        run_args.push(shell_escape(vol));
    }

    let mut env_keys: Vec<&String> = spec.env.keys().collect();
    env_keys.sort();
    for k in env_keys {
        let v = &spec.env[k];
        run_args.push("-e".to_string());
        run_args.push(shell_escape(&format!("{}={}", k, v)));
    }

    for raw_arg in &spec.extra_args {
        run_args.push(shell_escape(raw_arg));
    }

    run_args.push(shell_escape(image));
    for arg in &spec.command {
        run_args.push(shell_escape(arg));
    }

    let mkdir_part = match data_dir_expr {
        Some(d) => {
            if let Some(ref mode) = spec.data_dir_mode {
                format!(
                    "mkdir -p {} && chmod {} {} 2>/dev/null || true; ",
                    d,
                    shell_escape(mode),
                    d
                )
            } else {
                format!("mkdir -p {}; ", d)
            }
        }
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
           {extra_port_probes}\
           {mkdir_part}{run_cmd} >/dev/null; \
           {readiness_part}; \
         fi; \
         {db_init_part}\
         echo \"WS_SVC_PORT=$HOST_PORT\"",
        rt = rt,
        cname = cname_esc,
        start_port = start_port,
        extra_port_probes = extra_port_probes,
        mkdir_part = mkdir_part,
        run_cmd = run_args.join(" "),
        readiness_part = readiness_part,
        db_init_part = db_init_part,
    )
}

/// Expand `{db}` and `{ENV_KEY}` / `{ENV_KEY:-default}` placeholders in a declarative `init_db_cmd`.
fn expand_init_db_template(template: &str, db: &str, env: &HashMap<String, String>) -> String {
    let mut out = template.replace("{db}", db);
    // Replace {KEY:-default} or {KEY}
    while let Some(start) = out.find('{') {
        let Some(rel_end) = out[start + 1..].find('}') else {
            break;
        };
        let end = start + 1 + rel_end;
        let token = &out[start + 1..end];
        let (key, default_val) = match token.split_once(":-") {
            Some((k, d)) => (k, d),
            None => (token, ""),
        };
        if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            let val = env
                .get(key)
                .map(|s| s.as_str())
                .unwrap_or(default_val);
            out.replace_range(start..=end, &shell_escape(val));
        } else {
            break;
        }
    }
    out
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
    let Some(ref tpl) = spec.init_db_cmd else {
        return String::new();
    };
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
        let expanded = expand_init_db_template(tpl, &safe_db, &spec.env);
        cmds.push(format!(
            "{rt} exec {cname} sh -c {cmd} >/dev/null 2>&1 || true; ",
            rt = rt,
            cname = cname_esc,
            cmd = shell_escape(&expanded)
        ));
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

pub fn local_worker_service_add(
    name: &str,
    cfg: InfraServiceConfig,
    start_now: bool,
) -> Result<ResolvedInfraEndpoint> {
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
            WSError::Worker(
                "No container runtime (docker/podman) configured on this worker.".to_string(),
            )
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

pub fn local_worker_service_restart(name: &str) -> Result<ResolvedInfraEndpoint> {
    local_worker_service_stop(name)?;
    local_worker_service_start(name)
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
            .is_some_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true"
            });
        let primary_port = if running {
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
        let extra_ports_str = if running {
            Command::new(&runtime)
                .args([
                    "inspect",
                    "-f",
                    "{{index .Config.Labels \"ws.service_extra_ports\"}}",
                    &cname,
                ])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty() && s != "<no value>")
        } else if !spec.extra_ports.is_empty() {
            Some(
                spec.extra_ports
                    .iter()
                    .map(|p| p.host_port.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            )
        } else {
            None
        };
        let port_display = match extra_ports_str {
            Some(ep) => format!("{}, {}", primary_port, ep.replace(',', ", ")),
            None => primary_port,
        };
        rows.push(WorkerServiceStatusRow {
            name,
            image_or_url: spec.image.unwrap_or_default(),
            status: if running { "running" } else { "stopped" }.to_string(),
            port: port_display,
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
    fn test_builtin_catalog_loads_all_services_including_mailpit() {
        let cat = ServiceCatalog::from_builtin();
        for name in ["postgres", "redis", "minio", "mysql", "mongo", "mailpit"] {
            assert!(
                cat.lookup(name).is_some(),
                "expected builtin service '{}'",
                name
            );
        }
        let mailpit =
            resolve_service_spec_with_catalog("mailpit", &InfraServiceConfig::default(), ServiceScope::Worker, &cat)
                .unwrap();
        assert_eq!(mailpit.image.as_deref(), Some("axllent/mailpit:latest"));
        assert_eq!(mailpit.container_port, 1025);
        assert_eq!(mailpit.extra_ports.len(), 1);
        assert_eq!(mailpit.extra_ports[0].host_port, 8025);
        assert_eq!(mailpit.extra_ports[0].container_port, 8025);

        let minio =
            resolve_service_spec_with_catalog("minio", &InfraServiceConfig::default(), ServiceScope::Worker, &cat)
                .unwrap();
        assert_eq!(minio.container_port, 9000);
        assert_eq!(minio.extra_ports.len(), 1);
        assert_eq!(minio.extra_ports[0].host_port, 9001);
        assert_eq!(minio.data_dir_mode.as_deref(), Some("777"));
    }

    #[test]
    fn test_user_catalog_overrides_builtin_and_adds_custom_service() {
        let mut cat = ServiceCatalog::from_builtin();
        let user_yaml = r#"
mailpit:
  ports:
    - "0.0.0.0:8025:8025"
meilisearch:
  image_repo: getmeili/meilisearch
  default_tag: v1.12
  port: 7700
  data_mount: /meili_data
  url_template: "http://{host}:{port}"
"#;
        cat.merge_yaml_str(user_yaml, "user").unwrap();

        let mailpit =
            resolve_service_spec_with_catalog("mailpit", &InfraServiceConfig::default(), ServiceScope::Worker, &cat)
                .unwrap();
        assert_eq!(mailpit.extra_ports[0].bind_host, "0.0.0.0");
        assert_eq!(mailpit.extra_ports[0].host_port, 8025);
        assert_eq!(cat.sources.get("mailpit").map(|s| s.as_str()), Some("builtin+user"));

        let meili = resolve_service_spec_with_catalog(
            "meilisearch",
            &InfraServiceConfig::default(),
            ServiceScope::Worker,
            &cat,
        )
        .unwrap();
        assert_eq!(meili.image.as_deref(), Some("getmeili/meilisearch:v1.12"));
        assert_eq!(meili.container_port, 7700);
        assert_eq!(meili.data_mount_path.as_deref(), Some("/meili_data"));
    }

    #[test]
    fn test_extra_ports_and_docker_fields_in_ensure_script() {
        let cat = ServiceCatalog::from_builtin();
        let cfg = InfraServiceConfig {
            ports: vec!["8025:8025".to_string()],
            volumes: vec!["/tmp/custom:/custom:ro".to_string()],
            extra_args: vec!["--shm-size=256m".to_string()],
            databases: vec!["app_${WORKSPACE_NAME}".to_string()],
            ..Default::default()
        };
        let spec =
            resolve_service_spec_with_catalog("mysql", &cfg, ServiceScope::Worker, &cat).unwrap();
        let script = build_service_ensure_script(
            "docker",
            &spec,
            "ws-svc-global-mysql",
            Some("/tmp/data"),
            "proj",
            "feat",
        );
        assert!(script.contains("\"127.0.0.1:$EXTRA_PORT_0:8025\""));
        assert!(script.contains("ws.service_extra_ports=$EXTRA_PORT_0"));
        assert!(script.contains("/tmp/custom:/custom:ro"));
        assert!(script.contains("--shm-size=256m"));
        assert!(script.contains("--log-bin-trust-function-creators=1"));
        assert!(script.contains("CREATE DATABASE IF NOT EXISTS"));
        assert!(script.contains("app_feat"));
    }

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
        assert_eq!(
            pg.url,
            "postgresql://postgres:postgres@localhost:5433/postgres"
        );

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
