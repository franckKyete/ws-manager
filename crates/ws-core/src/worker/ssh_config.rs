use std::collections::HashSet;
use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use ssh2_config::{ParseRule, SshConfig};

use crate::errors::{Result, WSError};
use crate::worker::config::WorkerConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSshTarget {
    pub host_alias: String,
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub identity_files: Vec<PathBuf>,
    pub proxy_jump: Vec<ResolvedSshTarget>,
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if path == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(path)
}

pub fn default_ssh_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".ssh").join("config"))
}

pub fn default_known_hosts_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("WS_SSH_KNOWN_HOSTS") {
        if !p.trim().is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    dirs::home_dir().map(|h| h.join(".ssh").join("known_hosts"))
}

pub fn current_username() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "root".to_string())
}

pub fn load_ssh_config_from_path(path: &Path) -> Option<SshConfig> {
    if !path.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    SshConfig::default()
        .parse(
            &mut reader,
            ParseRule::ALLOW_UNKNOWN_FIELDS | ParseRule::ALLOW_UNSUPPORTED_FIELDS,
        )
        .ok()
}

pub fn resolve_ssh_target(worker: &WorkerConfig) -> Result<ResolvedSshTarget> {
    let ssh_cfg = default_ssh_config_path().and_then(|p| load_ssh_config_from_path(&p));
    let mut visited = HashSet::new();
    resolve_with_config(
        &worker.host,
        worker.user.as_deref(),
        worker.port,
        worker.identity_file.as_deref(),
        ssh_cfg.as_ref(),
        &mut visited,
    )
}

pub fn resolve_ssh_target_with_config(
    worker: &WorkerConfig,
    ssh_cfg: Option<&SshConfig>,
) -> Result<ResolvedSshTarget> {
    let mut visited = HashSet::new();
    resolve_with_config(
        &worker.host,
        worker.user.as_deref(),
        worker.port,
        worker.identity_file.as_deref(),
        ssh_cfg,
        &mut visited,
    )
}

/// Parse a jump host spec like `bastion`, `alice@bastion`, `bastion:2222`, `alice@bastion:2222`.
pub fn parse_host_spec(spec: &str) -> (Option<String>, String, Option<u16>) {
    let trimmed = spec.trim();
    let (user, rest) = match trimmed.split_once('@') {
        Some((u, r)) if !u.is_empty() => (Some(u.to_string()), r),
        _ => (None, trimmed),
    };

    // Handle IPv6 bracket notation [::1]:2222 or host:port
    if let Some(bracket_rest) = rest.strip_prefix('[') {
        if let Some((ip, after)) = bracket_rest.split_once(']') {
            let port = after
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok());
            return (user, ip.to_string(), port);
        }
    }

    // Only split on ':' if there is a single colon (host:port, not bare IPv6)
    if rest.matches(':').count() == 1 {
        if let Some((host, port_str)) = rest.split_once(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                return (user, host.to_string(), Some(port));
            }
        }
    }

    (user, rest.to_string(), None)
}

fn resolve_with_config(
    host_spec: &str,
    explicit_user: Option<&str>,
    explicit_port: Option<u16>,
    explicit_identity: Option<&str>,
    ssh_cfg: Option<&SshConfig>,
    visited: &mut HashSet<String>,
) -> Result<ResolvedSshTarget> {
    let (spec_user, host_alias, spec_port) = parse_host_spec(host_spec);
    if !visited.insert(host_alias.clone()) {
        return Err(WSError::Ssh(format!(
            "Cyclic ProxyJump detected involving host '{}'",
            host_alias
        )));
    }

    let params = ssh_cfg.map(|cfg| cfg.query(&host_alias));

    let hostname = params
        .as_ref()
        .and_then(|p| p.host_name.clone())
        .unwrap_or_else(|| host_alias.clone());

    let port = explicit_port
        .or(spec_port)
        .or_else(|| params.as_ref().and_then(|p| p.port))
        .unwrap_or(22);

    let user = explicit_user
        .map(|s| s.to_string())
        .or(spec_user)
        .or_else(|| params.as_ref().and_then(|p| p.user.clone()))
        .unwrap_or_else(current_username);

    let mut identity_files: Vec<PathBuf> = Vec::new();
    if let Some(id) = explicit_identity {
        identity_files.push(expand_tilde(id));
    }
    if let Some(ref p) = params {
        if let Some(ref ids) = p.identity_file {
            for id in ids {
                let expanded = expand_tilde(&id.to_string_lossy());
                if !identity_files.contains(&expanded) {
                    identity_files.push(expanded);
                }
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        for default_name in &["id_ed25519", "id_ecdsa", "id_rsa"] {
            let candidate = home.join(".ssh").join(default_name);
            if candidate.is_file() && !identity_files.contains(&candidate) {
                identity_files.push(candidate);
            }
        }
    }

    let mut proxy_jump = Vec::new();
    if let Some(ref p) = params {
        let jump_entries = p
            .ignored_fields
            .iter()
            .chain(p.unsupported_fields.iter())
            .filter(|(k, _)| k.eq_ignore_ascii_case("proxyjump"))
            .flat_map(|(_, vals)| vals.iter());
        for raw_jump in jump_entries {
            for jump_spec in raw_jump.split(',') {
                let jump_trimmed = jump_spec.trim();
                if jump_trimmed.is_empty() || jump_trimmed.eq_ignore_ascii_case("none") {
                    continue;
                }
                let resolved_jump =
                    resolve_with_config(jump_trimmed, None, None, None, ssh_cfg, visited)?;
                proxy_jump.push(resolved_jump);
            }
        }
    }

    visited.remove(&host_alias);

    Ok(ResolvedSshTarget {
        host_alias,
        hostname,
        port,
        user,
        identity_files,
        proxy_jump,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_parse_host_spec() {
        assert_eq!(
            parse_host_spec("buildbox"),
            (None, "buildbox".to_string(), None)
        );
        assert_eq!(
            parse_host_spec("alice@10.0.0.5:2222"),
            (Some("alice".to_string()), "10.0.0.5".to_string(), Some(2222))
        );
        assert_eq!(
            parse_host_spec("[::1]:2200"),
            (None, "::1".to_string(), Some(2200))
        );
    }

    #[test]
    fn test_resolve_ssh_config_with_proxy_jump() {
        let cfg_text = r#"
Host bastion
    HostName 203.0.113.10
    User jumpuser
    Port 2222

Host buildbox
    HostName 10.0.1.42
    User builder
    Port 2200
    IdentityFile ~/.ssh/build_key
    ProxyJump bastion
"#;
        let mut cursor = Cursor::new(cfg_text);
        let ssh_cfg = SshConfig::default()
            .parse(
                &mut cursor,
                ParseRule::ALLOW_UNKNOWN_FIELDS | ParseRule::ALLOW_UNSUPPORTED_FIELDS,
            )
            .unwrap();

        let worker = WorkerConfig::new("buildbox");
        let resolved = resolve_ssh_target_with_config(&worker, Some(&ssh_cfg)).unwrap();

        assert_eq!(resolved.hostname, "10.0.1.42");
        assert_eq!(resolved.user, "builder");
        assert_eq!(resolved.port, 2200);
        assert!(resolved
            .identity_files
            .iter()
            .any(|p| p.ends_with(".ssh/build_key")));
        assert_eq!(resolved.proxy_jump.len(), 1);
        assert_eq!(resolved.proxy_jump[0].hostname, "203.0.113.10");
        assert_eq!(resolved.proxy_jump[0].user, "jumpuser");
        assert_eq!(resolved.proxy_jump[0].port, 2222);
    }
}
