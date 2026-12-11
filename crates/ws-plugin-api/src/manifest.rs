//! Plugin manifest: `~/.config/ws/plugins/<id>.json`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::permission::{method_permission, valid_id, Permission, Risk};
use crate::protocol::KNOWN_EVENTS;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("manifest is not valid: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid manifest: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    pub name: String,
    #[serde(default)]
    pub about: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionSet {
    #[serde(default)]
    pub required: Vec<Permission>,
    #[serde(default)]
    pub optional: Vec<Permission>,
}

/// Optional rlimit overrides; the host caps them at its own maximums.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub address_space_mb: Option<u64>,
    pub nproc: Option<u64>,
    pub nofile: Option<u64>,
    pub cpu_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub protocol: u32,
    /// Absolute path of the plugin executable.
    pub entry: String,
    /// Mandatory: lowercase hex SHA-256 of the entry binary.
    pub entry_sha256: String,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub commands: Vec<CommandSpec>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub rpc_methods: Vec<String>,
    #[serde(default)]
    pub permissions: PermissionSet,
    #[serde(default)]
    pub limits: Limits,
}

/// Text shown at consent: no control characters (ANSI spoofing), bounded length.
fn plain(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

fn invalid<T>(msg: impl Into<String>) -> Result<T, ManifestError> {
    Err(ManifestError::Invalid(msg.into()))
}

impl Manifest {
    pub fn from_json(s: &str) -> Result<Self, ManifestError> {
        let m: Self = serde_json::from_str(s)?;
        m.validate()?;
        Ok(m)
    }

    pub fn all_permissions(&self) -> impl Iterator<Item = &Permission> {
        self.permissions
            .required
            .iter()
            .chain(&self.permissions.optional)
    }

    /// Highest risk among everything requested; computed by the core, never self-declared.
    pub fn risk(&self) -> Option<Risk> {
        self.all_permissions().map(Permission::risk).max()
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if !valid_id(&self.id) {
            return invalid(format!("id '{}' must match ^[a-z][a-z0-9-]*$", self.id));
        }
        if !plain(&self.name, 64) || !plain(&self.version, 32) {
            return invalid("name and version are required, plain text, at most 64 / 32 bytes");
        }
        if self
            .commands
            .iter()
            .any(|c| c.about.len() > 200 || c.about.chars().any(char::is_control))
        {
            return invalid("command 'about' must be plain text of at most 200 bytes");
        }
        if self.protocol == 0 {
            return invalid("protocol must be >= 1");
        }
        if !crate::permission::clean_abs_path(&self.entry) {
            return invalid("entry must be a clean absolute path");
        }
        if self.entry_sha256.len() != 64
            || !self
                .entry_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return invalid("entry_sha256 must be 64 lowercase hex characters");
        }
        for (i, c) in self.commands.iter().enumerate() {
            if !valid_id(&c.name) || self.commands[..i].iter().any(|o| o.name == c.name) {
                return invalid(format!("command '{}' is invalid or duplicated", c.name));
            }
        }
        let dup = |v: &[String]| v.iter().enumerate().any(|(i, x)| v[..i].contains(x));
        if dup(&self.events) || dup(&self.rpc_methods) {
            return invalid("events and rpc_methods must not contain duplicates");
        }
        if let Some(e) = self
            .events
            .iter()
            .find(|e| !KNOWN_EVENTS.contains(&e.as_str()))
        {
            return invalid(format!("unknown event '{e}'"));
        }
        let method_ok = |m: &str| {
            m.split_once('.')
                .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
                && m.bytes()
                    .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
                && method_permission(m).is_none()
        };
        if let Some(m) = self.rpc_methods.iter().find(|m| !method_ok(m)) {
            return invalid(format!(
                "rpc method '{m}' must be dot-namespaced, lowercase, and not a core method"
            ));
        }
        let all: Vec<_> = self.all_permissions().collect();
        if let Some(p) = all.iter().enumerate().find(|(i, p)| all[..*i].contains(p)) {
            return invalid(format!("permission '{}' is listed twice", p.1));
        }
        if !self.events.is_empty() && !all.iter().any(|p| p.to_string() == "ws.events") {
            return invalid("events are declared but ws.events is not requested");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn base() -> Value {
        json!({
            "id": "probe", "name": "Probe", "version": "0.1.0", "protocol": 1,
            "entry": "/usr/bin/ws-plugin-probe", "entry_sha256": "a".repeat(64),
            "commands": [{"name": "probe", "about": "x"}],
            "events": ["tick"], "rpc_methods": ["probe.echo"],
            "permissions": {"required": ["ws.workspaces.read", "ws.events"], "optional": ["fs.read:${PROJECT_ROOTS}"]}
        })
    }

    fn parse(v: Value) -> Result<Manifest, ManifestError> {
        Manifest::from_json(&v.to_string())
    }

    fn with(key: &str, val: Value) -> Value {
        let mut v = base();
        v[key] = val;
        v
    }

    #[test]
    fn accepts_a_valid_manifest() {
        let m = parse(base()).unwrap();
        assert_eq!(m.risk(), Some(Risk::Medium));
        assert!(!m.autostart);
        assert_eq!(m.limits, Limits::default());
    }

    #[test]
    fn plugin_call_is_accepted_and_manifest_round_trips() {
        let mut v = base();
        v["permissions"]["optional"] = json!(["ws.plugin.call:other", "net:port:443"]);
        let m = parse(v).unwrap();
        assert_eq!(m.risk(), Some(Risk::High));
        let again = Manifest::from_json(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(again, m);
    }

    #[test]
    fn rejects_invalid_manifests() {
        let cases = [
            with("id", json!("Bad_Id")),
            with("protocol", json!(0)),
            with("entry", json!("relative/bin")),
            with("entry_sha256", json!("ABC")),
            with("commands", json!([{"name": "a"}, {"name": "a"}])),
            with("events", json!(["made.up"])),
            with("rpc_methods", json!(["nodot"])),
            with("rpc_methods", json!(["process.input"])),
            with("rpc_methods", json!(["probe.echo", "probe.echo"])),
            with("events", json!(["tick", "tick"])),
            with("name", json!("\u{1b}[31mevil")),
            with("entry", json!("/opt/../etc/x")),
            with("permissions", json!({"required": ["ws.nope"]})),
            with(
                "permissions",
                json!({"required": ["net:example.com:443", "ws.events"]}),
            ),
            with(
                "permissions",
                json!({"required": ["ws.events", "ws.events"]}),
            ),
            with("permissions", json!({"required": ["ws.workspaces.read"]})),
            with("surprise", json!(true)),
        ];
        for case in cases {
            assert!(parse(case.clone()).is_err(), "should reject {case}");
        }
        let mut no_hash = base();
        no_hash.as_object_mut().unwrap().remove("entry_sha256");
        assert!(parse(no_hash).is_err());
    }
}
