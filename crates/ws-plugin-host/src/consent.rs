//! Consent: show what a plugin asks for (risk computed by the core), collect the
//! user's choices, and demand an extra explicit confirmation for Highest-risk permissions.

use std::io::{BufRead, Write};

use std::collections::BTreeMap;
use thiserror::Error;
use ws_plugin_api::{Manifest, Permission, Risk};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionItem {
    pub permission: Permission,
    pub risk: Risk,
    pub extra_confirmation: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentRequest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub entry: String,
    pub entry_sha256: String,
    pub required: Vec<PermissionItem>,
    pub optional: Vec<PermissionItem>,
    /// Callees and their permissions, or `None` for one that is not installed.
    pub reachable: Vec<(String, Option<Vec<PermissionItem>>)>,
    /// Installed plugins that may call this one, and so get its permissions too.
    pub callers: Vec<String>,
    pub autostart: bool,
    pub commands: Vec<String>,
    pub rpc_methods: Vec<String>,
    /// The version this one replaces.
    pub replaces: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConsentError {
    #[error("consent declined")]
    Declined,
    #[error("extra confirmation declined for '{0}'")]
    ExtraDeclined(String),
    #[error("consent_required: plugin '{0}' needs approval. run: ws plugin grant {0}")]
    NonInteractive(String),
}

pub fn risk_label(r: Risk) -> &'static str {
    match r {
        Risk::Low => "low",
        Risk::Medium => "medium",
        Risk::High => "HIGH",
        Risk::Highest => "HIGHEST",
    }
}

/// Text from a manifest or a project, safe to show: anything that is not plain ASCII is
/// spelled out, so it can neither reorder the line nor pass for something else.
pub(crate) fn printable(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ' ' | '\n' => c.to_string(),
            c if c.is_ascii_graphic() => c.to_string(),
            c => c.escape_unicode().to_string(),
        })
        .collect()
}

fn item(p: &Permission) -> PermissionItem {
    PermissionItem {
        permission: p.clone(),
        risk: p.risk(),
        extra_confirmation: p.needs_extra_confirmation(),
    }
}

impl ConsentRequest {
    pub fn for_manifest(m: &Manifest) -> Self {
        Self {
            id: m.id.clone(),
            name: m.name.clone(),
            version: m.version.clone(),
            entry: m.entry.clone(),
            entry_sha256: m.entry_sha256.clone(),
            required: m.permissions.required.iter().map(item).collect(),
            optional: m.permissions.optional.iter().map(item).collect(),
            reachable: vec![],
            callers: vec![],
            autostart: m.autostart,
            commands: m.commands.iter().map(|c| c.name.clone()).collect(),
            rpc_methods: m.rpc_methods.clone(),
            replaces: None,
        }
    }

    /// Add what the plugin could get done through the plugins it may call, directly or
    /// further down: each callee's permissions are in effect the caller's too.
    pub fn with_callees(mut self, m: &Manifest, installed: &BTreeMap<String, Manifest>) -> Self {
        let callees = |m: &Manifest| -> Vec<String> {
            m.all_permissions()
                .filter_map(|p| match p {
                    Permission::PluginCall(id) => Some(id.clone()),
                    _ => None,
                })
                .collect()
        };
        let mut queue = callees(m);
        let mut seen = vec![m.id.clone()];
        while let Some(id) = queue.pop() {
            if seen.contains(&id) {
                continue;
            }
            seen.push(id.clone());
            let permissions = match installed.get(&id) {
                Some(callee) => {
                    queue.extend(callees(callee));
                    Some(callee.all_permissions().map(item).collect())
                }
                None => None,
            };
            self.reachable.push((id, permissions));
        }
        self.reachable.sort_by(|a, b| a.0.cmp(&b.0));
        self
    }

    pub fn render(&self) -> String {
        let mut s = format!(
            "Plugin '{}' ({} {})\n  binary: {}\n  sha256: {}\n",
            self.id, self.name, self.version, self.entry, self.entry_sha256
        );
        if let Some(old) = &self.replaces {
            s += &format!("  REPLACES the installed version {old} and takes over its data\n");
        }
        let folder = std::path::Path::new(&self.entry).parent();
        s += &format!(
            "  it can read and run everything in: {}\n",
            folder.map_or_else(|| "/".to_string(), |f| f.display().to_string())
        );
        if self.autostart {
            s += "  runs in the background whenever the daemon runs\n";
        }
        if !self.commands.is_empty() {
            s += &format!("  adds commands: {}\n", self.commands.join(", "));
        }
        if !self.rpc_methods.is_empty() {
            s += &format!(
                "  other plugins can call: {}\n",
                self.rpc_methods.join(", ")
            );
        }
        for (title, items) in [("required", &self.required), ("optional", &self.optional)] {
            for it in items {
                s += &format!(
                    "  [{title}] {} (risk: {})\n",
                    it.permission,
                    risk_label(it.risk)
                );
            }
        }
        if !self.callers.is_empty() {
            s += &format!(
                "  callable by: {} (they can use these permissions through it)\n",
                self.callers.join(", ")
            );
        }
        for (callee, permissions) in &self.reachable {
            s += &format!("  reachable through this plugin, via '{callee}':\n");
            match permissions {
                Some(items) => {
                    for it in items {
                        s += &format!("    {} (risk: {})\n", it.permission, risk_label(it.risk));
                    }
                }
                None => s += "    unknown: it is not installed yet\n",
            }
        }
        printable(&s)
    }
}

pub trait Prompter {
    fn confirm_required(&mut self, req: &ConsentRequest) -> bool;
    fn choose_optional(&mut self, item: &PermissionItem) -> bool;
    fn confirm_extra(&mut self, item: &PermissionItem) -> bool;
    /// May a plugin push to and pull from this URL with the user's credentials?
    fn confirm_remote(
        &mut self,
        project: &str,
        repo: &str,
        url: &str,
        previous: Option<&str>,
    ) -> bool;
}

/// All required permissions or nothing; optional ones individually; Highest-risk ones
/// need the extra confirmation. Returns the permissions to record as granted.
pub fn run_consent(
    req: &ConsentRequest,
    p: &mut dyn Prompter,
) -> Result<Vec<Permission>, ConsentError> {
    if !p.confirm_required(req) {
        return Err(ConsentError::Declined);
    }
    let mut granted = Vec::new();
    for it in &req.required {
        if it.extra_confirmation && !p.confirm_extra(it) {
            return Err(ConsentError::ExtraDeclined(it.permission.to_string()));
        }
        granted.push(it.permission.clone());
    }
    for it in &req.optional {
        if p.choose_optional(it) && (!it.extra_confirmation || p.confirm_extra(it)) {
            granted.push(it.permission.clone());
        }
    }
    Ok(granted)
}

/// With no TTY there is no prompter: fail with `consent_required` and a hint.
pub fn consent_or_fail(
    req: &ConsentRequest,
    p: Option<&mut dyn Prompter>,
) -> Result<Vec<Permission>, ConsentError> {
    match p {
        Some(p) => run_consent(req, p),
        None => Err(ConsentError::NonInteractive(req.id.clone())),
    }
}

/// Line-based prompter for a terminal (or any reader/writer pair).
pub struct TextPrompter<R, W> {
    pub input: R,
    pub out: W,
}

impl<R: BufRead, W: Write> TextPrompter<R, W> {
    fn ask(&mut self, question: &str) -> String {
        let _ = write!(self.out, "{question} ");
        let _ = self.out.flush();
        let mut line = String::new();
        let _ = self.input.read_line(&mut line);
        line.trim().to_lowercase()
    }
}

impl<R: BufRead, W: Write> Prompter for TextPrompter<R, W> {
    fn confirm_required(&mut self, req: &ConsentRequest) -> bool {
        let _ = write!(self.out, "{}", req.render());
        matches!(
            self.ask("Grant all required permissions? [y/N]").as_str(),
            "y" | "yes"
        )
    }

    fn choose_optional(&mut self, item: &PermissionItem) -> bool {
        let q = format!(
            "Also grant optional '{}' (risk: {})? [y/N]",
            printable(&item.permission.to_string()),
            risk_label(item.risk)
        );
        matches!(self.ask(&q).as_str(), "y" | "yes")
    }

    fn confirm_extra(&mut self, item: &PermissionItem) -> bool {
        let q = format!(
            "'{}' is equivalent to broad access. Type 'yes' to confirm:",
            printable(&item.permission.to_string())
        );
        self.ask(&q) == "yes"
    }

    fn confirm_remote(
        &mut self,
        project: &str,
        repo: &str,
        url: &str,
        previous: Option<&str>,
    ) -> bool {
        let was = previous.map_or(String::new(), |p| format!("  was:        {p}\n"));
        // One labelled line each, the URL last: nothing can follow it and disguise it.
        let q = format!(
            "\nLet this plugin push and pull with your credentials?\n  repository: {repo}\n  \
             project:    {project}\n{was}  url:        {url}\n"
        );
        let q = printable(&q) + "Allow? [y/N]";
        matches!(self.ask(&q).as_str(), "y" | "yes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request() -> ConsentRequest {
        let m = Manifest::from_json(
            &json!({
                "id": "probe", "name": "Probe", "version": "1", "protocol": 1,
                "entry": "/usr/bin/true", "entry_sha256": "a".repeat(64),
                "permissions": {
                    "required": ["ws.workspaces.read", "ws.process.input"],
                    "optional": ["net:port:443", "ws.exec.run"]
                }
            })
            .to_string(),
        )
        .unwrap();
        ConsentRequest::for_manifest(&m)
    }

    fn answers(a: &str) -> TextPrompter<&[u8], Vec<u8>> {
        TextPrompter {
            input: a.as_bytes(),
            out: Vec::new(),
        }
    }

    #[test]
    fn renders_risk_levels_computed_by_the_core() {
        let text = request().render();
        assert!(text.contains("ws.workspaces.read (risk: low)"));
        assert!(text.contains("ws.process.input (risk: HIGHEST)"));
        assert!(text.contains(&"a".repeat(64)));
    }

    #[test]
    fn full_consent_with_extra_confirmation_and_optional_choices() {
        // y (required), yes (extra for process.input), y (net), n (exec.run)
        let mut p = answers("y\nyes\ny\nn\n");
        let granted = run_consent(&request(), &mut p).unwrap();
        let names: Vec<_> = granted.iter().map(|g| g.to_string()).collect();
        assert_eq!(
            names,
            ["ws.workspaces.read", "ws.process.input", "net:port:443"]
        );
    }

    #[test]
    fn declining_required_or_extra_grants_nothing() {
        assert_eq!(
            run_consent(&request(), &mut answers("n\n")),
            Err(ConsentError::Declined)
        );
        assert_eq!(
            run_consent(&request(), &mut answers("y\ny\n")), // "y" is not enough for extra
            Err(ConsentError::ExtraDeclined("ws.process.input".into()))
        );
    }

    #[test]
    fn declined_extra_on_an_optional_skips_only_that_permission() {
        let granted = run_consent(&request(), &mut answers("y\nyes\nn\ny\nno\n")).unwrap();
        assert_eq!(granted.len(), 2);
    }

    #[test]
    fn no_tty_fails_with_consent_required_and_a_hint() {
        let err = consent_or_fail(&request(), None).unwrap_err();
        assert!(err.to_string().contains("consent_required"));
        assert!(err.to_string().contains("ws plugin grant probe"));
    }
}
