pub mod detect;
pub mod diagnose;
pub mod mise;
pub mod sys_pkg;

use std::collections::BTreeMap;

pub use detect::{collect_repo_commands, resolve_toolchain_spec};
pub use diagnose::{analyze_failure, format_failure_hints, MissingDepHint};
pub use mise::{
    build_mise_exec_cmd, build_mise_install_script, render_mise_toml, ResolvedToolchainEntry,
    ToolchainRegistry, TOOLCHAINS_REGISTRY_REL_PATH,
};
pub use sys_pkg::{
    build_sys_pkg_install_script, build_sys_pkg_missing_check_script, format_manual_install_command,
    map_canonical_package, map_canonical_packages, PkgManager,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedToolchainSpec {
    pub tools: BTreeMap<String, String>,
    pub system_packages: Vec<String>,
    pub php_extensions: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub workspace_scoped: bool,
    pub spec_hash: String,
    pub sources: Vec<String>,
}

impl ResolvedToolchainSpec {
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty() && self.system_packages.is_empty() && self.env.is_empty()
    }

    pub fn recompute_hash(&mut self) {
        let mut h = blake3::Hasher::new();
        for (k, v) in &self.tools {
            h.update(b"tool:");
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(b"\n");
        }
        for pkg in &self.system_packages {
            h.update(b"pkg:");
            h.update(pkg.as_bytes());
            h.update(b"\n");
        }
        for ext in &self.php_extensions {
            h.update(b"phpext:");
            h.update(ext.as_bytes());
            h.update(b"\n");
        }
        for (k, v) in &self.env {
            h.update(b"env:");
            h.update(k.as_bytes());
            h.update(b"=");
            h.update(v.as_bytes());
            h.update(b"\n");
        }
        let hex = h.finalize().to_hex().to_string();
        self.spec_hash = hex[..12].to_string();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolchainDepKind {
    Tool,
    SystemPackage,
    PhpExtension,
}

/// Parse `<name>@<version>` (defaulting version to `"latest"` if `@` is omitted).
pub fn parse_tool_spec(raw: &str) -> (String, String) {
    if let Some((name, ver)) = raw.rsplit_once('@') {
        if !name.trim().is_empty() && !ver.trim().is_empty() {
            return (name.trim().to_string(), ver.trim().to_string());
        }
    }
    (raw.trim().to_string(), "latest".to_string())
}

/// Add or remove a tool, system package, or PHP extension in `ws-project.yml`
/// (either at project root `toolchain:` or under `repositories.<repo>.toolchain:`).
pub fn update_project_toolchain_yaml(
    config_path: &std::path::Path,
    repo: Option<&str>,
    kind: ToolchainDepKind,
    name: &str,
    version: Option<&str>,
    add: bool,
) -> crate::errors::Result<bool> {
    use crate::errors::WSError;
    use serde_yaml::{Mapping, Value};

    let raw = std::fs::read_to_string(config_path)?;
    let mut doc: Value = serde_yaml::from_str(&raw)
        .map_err(|e| WSError::Config(format!("Failed to parse {}: {}", config_path.display(), e)))?;

    let root_map = doc
        .as_mapping_mut()
        .ok_or_else(|| WSError::Config("ws-project.yml root must be a YAML mapping".to_string()))?;

    let target_map: &mut Mapping = if let Some(repo_name) = repo {
        let repos = root_map
            .get_mut(Value::String("repositories".to_string()))
            .and_then(|v| v.as_mapping_mut())
            .ok_or_else(|| {
                WSError::Config("ws-project.yml has no 'repositories' section".to_string())
            })?;
        repos
            .get_mut(Value::String(repo_name.to_string()))
            .and_then(|v| v.as_mapping_mut())
            .ok_or_else(|| {
                WSError::Config(format!(
                    "Repository '{}' not found in ws-project.yml",
                    repo_name
                ))
            })?
    } else {
        root_map
    };

    let tc_key = Value::String("toolchain".to_string());
    if add && !target_map.contains_key(&tc_key) {
        target_map.insert(tc_key.clone(), Value::Mapping(Mapping::new()));
    }

    let Some(tc_map) = target_map
        .get_mut(&tc_key)
        .and_then(|v| v.as_mapping_mut())
    else {
        return Ok(false);
    };

    let changed = match kind {
        ToolchainDepKind::Tool => {
            let k = Value::String("tools".to_string());
            if add {
                if !tc_map.contains_key(&k) {
                    tc_map.insert(k.clone(), Value::Mapping(Mapping::new()));
                }
                if let Some(m) = tc_map.get_mut(&k).and_then(|v| v.as_mapping_mut()) {
                    m.insert(
                        Value::String(name.to_string()),
                        Value::String(version.unwrap_or("latest").to_string()),
                    );
                    true
                } else {
                    false
                }
            } else if let Some(m) = tc_map.get_mut(&k).and_then(|v| v.as_mapping_mut()) {
                let removed = m.remove(Value::String(name.to_string())).is_some();
                if m.is_empty() {
                    tc_map.remove(&k);
                }
                removed
            } else {
                false
            }
        }
        ToolchainDepKind::SystemPackage | ToolchainDepKind::PhpExtension => {
            let field = if kind == ToolchainDepKind::SystemPackage {
                "system_packages"
            } else {
                "php_extensions"
            };
            let k = Value::String(field.to_string());
            if add {
                if !tc_map.contains_key(&k) {
                    tc_map.insert(k.clone(), Value::Sequence(Vec::new()));
                }
                if let Some(seq) = tc_map.get_mut(&k).and_then(|v| v.as_sequence_mut()) {
                    let val = Value::String(name.to_string());
                    if !seq.contains(&val) {
                        seq.push(val);
                    }
                    true
                } else {
                    false
                }
            } else if let Some(seq) = tc_map.get_mut(&k).and_then(|v| v.as_sequence_mut()) {
                let before = seq.len();
                seq.retain(|v| v.as_str() != Some(name));
                let removed = seq.len() != before;
                if seq.is_empty() {
                    tc_map.remove(&k);
                }
                removed
            } else {
                false
            }
        }
    };

    if tc_map.is_empty() {
        target_map.remove(&tc_key);
    }

    if changed {
        let out = serde_yaml::to_string(&doc)
            .map_err(|e| WSError::Config(format!("Failed to serialize ws-project.yml: {}", e)))?;
        std::fs::write(config_path, out)?;
    }

    Ok(changed)
}
