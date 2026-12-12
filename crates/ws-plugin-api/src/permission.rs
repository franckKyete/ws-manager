//! The single permission vocabulary: `ws.*` for core API access, and
//! `fs.read:`, `fs.write:`, `net:port:`, `exec:` for OS access.

use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use thiserror::Error;

/// Plugin ids and command names: `^[a-z][a-z0-9-]*$`.
pub(crate) fn valid_id(s: &str) -> bool {
    let mut c = s.chars();
    matches!(c.next(), Some('a'..='z'))
        && c.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Placeholder expanded by the host at spawn to the registered project roots.
pub const PROJECT_ROOTS: &str = "${PROJECT_ROOTS}";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    Low,
    Medium,
    High,
    Highest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WsPermission {
    WorkspacesRead,
    WorkspacesWrite,
    GitWrite,
    ExecRun,
    ProcessRead,
    ProcessOutput,
    ProcessControl,
    ProcessInput,
    Events,
}

impl WsPermission {
    const ALL: [(Self, &'static str); 9] = [
        (Self::WorkspacesRead, "ws.workspaces.read"),
        (Self::WorkspacesWrite, "ws.workspaces.write"),
        (Self::GitWrite, "ws.git.write"),
        (Self::ExecRun, "ws.exec.run"),
        (Self::ProcessRead, "ws.process.read"),
        (Self::ProcessOutput, "ws.process.output"),
        (Self::ProcessControl, "ws.process.control"),
        (Self::ProcessInput, "ws.process.input"),
        (Self::Events, "ws.events"),
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::WorkspacesRead => "ws.workspaces.read",
            Self::WorkspacesWrite => "ws.workspaces.write",
            Self::GitWrite => "ws.git.write",
            Self::ExecRun => "ws.exec.run",
            Self::ProcessRead => "ws.process.read",
            Self::ProcessOutput => "ws.process.output",
            Self::ProcessControl => "ws.process.control",
            Self::ProcessInput => "ws.process.input",
            Self::Events => "ws.events",
        }
    }

    pub fn risk(self) -> Risk {
        match self {
            Self::WorkspacesRead | Self::ProcessRead | Self::Events => Risk::Low,
            Self::ProcessOutput => Risk::Medium,
            Self::WorkspacesWrite | Self::GitWrite | Self::ProcessControl => Risk::High,
            Self::ExecRun | Self::ProcessInput => Risk::Highest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum Permission {
    Ws(WsPermission),
    /// `ws.plugin.call:<callee-id>`: scoped to one named callee.
    PluginCall(String),
    FsRead(String),
    FsWrite(String),
    /// `net:port:<n>`: any host on that port.
    NetPort(u16),
    Exec(String),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PermissionError {
    #[error("unknown permission '{0}'")]
    Unknown(String),
    #[error("invalid permission '{0}': {1}")]
    Invalid(String, &'static str),
}

impl Permission {
    pub fn risk(&self) -> Risk {
        match self {
            Self::Ws(w) => w.risk(),
            Self::PluginCall(_) | Self::FsRead(_) => Risk::Medium,
            Self::NetPort(_) | Self::Exec(_) => Risk::High,
            // Files the user later runs or that configure their tools (git config,
            // project setup commands, scripts) turn a write into running code as them.
            Self::FsWrite(_) => Risk::Highest,
        }
    }

    /// Highest-risk permissions need an extra explicit confirmation at consent.
    pub fn needs_extra_confirmation(&self) -> bool {
        self.risk() == Risk::Highest
    }
}

impl FromStr for Permission {
    type Err = PermissionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some((p, _)) = WsPermission::ALL.iter().find(|(_, n)| *n == s) {
            return Ok(Self::Ws(*p));
        }
        let bad = |why| PermissionError::Invalid(s.to_string(), why);
        let (kind, arg) = s
            .split_once(':')
            .ok_or_else(|| PermissionError::Unknown(s.into()))?;
        match kind {
            "ws.plugin.call" if valid_id(arg) => Ok(Self::PluginCall(arg.into())),
            "ws.plugin.call" => Err(bad("callee must be a plugin id")),
            "fs.read" => fs_path(arg).map(Self::FsRead).ok_or_else(|| bad(FS_HINT)),
            "fs.write" => fs_path(arg).map(Self::FsWrite).ok_or_else(|| bad(FS_HINT)),
            "exec" if clean_abs_path(arg) => Ok(Self::Exec(arg.into())),
            "exec" => Err(bad("binary must be a clean absolute path")),
            "net" => match arg
                .strip_prefix("port:")
                .and_then(|p| p.parse::<u16>().ok().filter(|n| p == n.to_string()))
            {
                Some(port) if port > 0 => Ok(Self::NetPort(port)),
                _ => Err(bad(
                    "only 'net:port:<n>' is supported; host-scoped grants need a proxy",
                )),
            },
            _ => Err(PermissionError::Unknown(s.into())),
        }
    }
}

const FS_HINT: &str =
    "path must be a clean absolute path (not '/') or ${PROJECT_ROOTS}[/...]: no '.', '..', empty components or trailing '/'";

/// Absolute, normalized, at least one real component, no control characters.
pub(crate) fn clean_abs_path(p: &str) -> bool {
    p.starts_with('/')
        && !p.chars().any(char::is_control)
        && p[1..]
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..")
}

fn fs_path(p: &str) -> Option<String> {
    let ok = match p.strip_prefix(PROJECT_ROOTS) {
        Some("") => true,
        Some(rest) => clean_abs_path(rest),
        None => clean_abs_path(p),
    };
    ok.then(|| p.to_string())
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ws(w) => f.write_str(w.name()),
            Self::PluginCall(id) => write!(f, "ws.plugin.call:{id}"),
            Self::FsRead(p) => write!(f, "fs.read:{p}"),
            Self::FsWrite(p) => write!(f, "fs.write:{p}"),
            Self::NetPort(n) => write!(f, "net:port:{n}"),
            Self::Exec(b) => write!(f, "exec:{b}"),
        }
    }
}

impl From<Permission> for String {
    fn from(p: Permission) -> Self {
        p.to_string()
    }
}

impl TryFrom<String> for Permission {
    type Error = PermissionError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

/// What a core API method requires from the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Always allowed (rate-limited by the host).
    Open,
    Ws(WsPermission),
    /// Needs `ws.plugin.call:<callee>` for the callee named in the params.
    PluginCall,
}

/// The single method-to-permission map. `None` means the method is unknown.
pub fn method_permission(method: &str) -> Option<Gate> {
    use WsPermission::*;
    let ws = |p| Some(Gate::Ws(p));
    match method {
        "register" | "log.write" => Some(Gate::Open),
        "core.info" | "core.paths" | "core.stats" | "project.list" | "project.get"
        | "workspace.list" | "workspace.get" | "workspace.status" | "repo.list" | "git.status"
        | "git.branches" | "env.get" | "lifecycle.status" | "plugin.list" | "plugin.info" => {
            ws(WorkspacesRead)
        }
        "project.init" | "project.add" | "project.fetch" | "project.sync" | "project.register"
        | "project.unregister" | "workspace.create" | "workspace.end" | "repo.add"
        | "repo.remove" | "repo.lock" | "repo.unlock" | "env.sync" => ws(WorkspacesWrite),
        "git.push" | "git.pull" => ws(GitWrite),
        "workspace.exec" | "lifecycle.run" => ws(ExecRun),
        "process.list" | "process.get" | "process.state" => ws(ProcessRead),
        "process.output" | "process.screen" | "process.scrollback" => ws(ProcessOutput),
        "process.start" | "process.stop" | "process.restart" | "process.attach"
        | "process.detach" => ws(ProcessControl),
        "process.input" => ws(ProcessInput),
        "event.subscribe" | "event.unsubscribe" => ws(Events),
        "plugin.call" => Some(Gate::PluginCall),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_round_trips_every_form() {
        for s in [
            "ws.workspaces.read",
            "ws.process.input",
            "ws.events",
            "ws.plugin.call:probe",
            "fs.read:${PROJECT_ROOTS}",
            "fs.write:${PROJECT_ROOTS}/build",
            "fs.read:/srv/data",
            "net:port:443",
            "exec:/usr/bin/git",
        ] {
            let p: Permission = s.parse().unwrap();
            assert_eq!(p.to_string(), s);
        }
    }

    #[test]
    fn rejects_bad_permissions() {
        for s in [
            "ws.nope",
            "net:example.com:443",
            "net:port:0",
            "net:port:99999",
            "fs.read:relative/x",
            "fs.read:/a/../etc",
            "fs.read:/",
            "fs.read://",
            "fs.read:/.",
            "fs.read:/a/",
            "fs.read:/a//b",
            "fs.read:${PROJECT_ROOTS}x",
            "exec:/",
            "exec:/usr/bin/",
            "net:port:+443",
            "net:port:0443",
            "fs.write:/tmp/x\ny",
            "exec:git",
            "ws.plugin.call:Bad_Id",
            "secrets.vault",
            "fs.read",
        ] {
            assert!(s.parse::<Permission>().is_err(), "{s} should be rejected");
        }
    }

    #[test]
    fn risk_levels_and_extra_confirmation() {
        let risk = |s: &str| s.parse::<Permission>().unwrap().risk();
        assert_eq!(risk("ws.workspaces.read"), Risk::Low);
        assert_eq!(risk("ws.process.output"), Risk::Medium);
        assert_eq!(risk("fs.write:/x"), Risk::Highest);
        assert_eq!(risk("ws.process.input"), Risk::Highest);
        assert!("ws.exec.run"
            .parse::<Permission>()
            .unwrap()
            .needs_extra_confirmation());
        assert!(!"ws.git.write"
            .parse::<Permission>()
            .unwrap()
            .needs_extra_confirmation());
    }

    #[test]
    fn every_api_method_maps_to_exactly_one_gate() {
        let methods = [
            "core.info",
            "core.paths",
            "core.stats",
            "project.list",
            "project.get",
            "project.init",
            "project.add",
            "project.fetch",
            "project.sync",
            "project.register",
            "project.unregister",
            "workspace.list",
            "workspace.get",
            "workspace.status",
            "workspace.create",
            "workspace.end",
            "workspace.exec",
            "repo.list",
            "repo.add",
            "repo.remove",
            "repo.lock",
            "repo.unlock",
            "git.status",
            "git.branches",
            "git.push",
            "git.pull",
            "env.get",
            "env.sync",
            "lifecycle.status",
            "lifecycle.run",
            "process.list",
            "process.get",
            "process.state",
            "process.output",
            "process.screen",
            "process.scrollback",
            "process.start",
            "process.stop",
            "process.restart",
            "process.attach",
            "process.detach",
            "process.input",
            "event.subscribe",
            "event.unsubscribe",
            "plugin.list",
            "plugin.info",
            "plugin.call",
            "log.write",
            "register",
        ];
        let mut seen = std::collections::HashSet::new();
        for m in methods {
            assert!(method_permission(m).is_some(), "{m} is unmapped");
            if let Some(Gate::Ws(p)) = method_permission(m) {
                seen.insert(p.name());
            }
        }
        assert_eq!(
            seen.len(),
            WsPermission::ALL.len(),
            "every ws.* permission gates a method"
        );
    }

    #[test]
    fn method_map_covers_the_api_and_rejects_unknowns() {
        assert_eq!(method_permission("log.write"), Some(Gate::Open));
        assert_eq!(
            method_permission("process.input"),
            Some(Gate::Ws(WsPermission::ProcessInput))
        );
        assert_eq!(
            method_permission("git.push"),
            Some(Gate::Ws(WsPermission::GitWrite))
        );
        assert_eq!(method_permission("plugin.call"), Some(Gate::PluginCall));
        assert_eq!(method_permission("config.set"), None);
        assert_eq!(method_permission("kv.get"), None);
    }
}
