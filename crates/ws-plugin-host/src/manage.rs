//! What `ws plugin ...` does. Kept here, with the prompter and the answers passed in, so
//! that consent is testable and the CLI stays a thin shell.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use ws_plugin_api::{Manifest, Permission, WsPermission};

use crate::api;
use crate::audit::{AuditLog, Event, Kind};
use crate::consent::{consent_or_fail, printable, risk_label, ConsentRequest, Prompter};
use crate::fsutil::{ensure_private_dir, write_private_atomic};
use crate::gitops::remote_port;
use crate::grants::{evaluate, GrantState, GrantStore};
use crate::launch::{entry_matches, LaunchContext};
use crate::paths::PluginDirs;
use crate::policy::{Policy, PolicyContext};
use crate::registry::Registry;
use crate::remotes::RemoteStore;
use crate::sandbox::check_support;

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

pub struct Manager {
    pub ctx: LaunchContext,
    /// Command names plugins may not take.
    pub reserved: Vec<String>,
}

/// One line of `ws plugin doctor`: whether it passed, and what was checked or is wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub ok: bool,
    pub what: String,
}

/// What the user accepted: permissions, remotes, and what to tell them about the rest.
struct Consent {
    permissions: Vec<Permission>,
    remotes: Vec<(PathBuf, String, String)>,
    notes: String,
}

/// The id as the manifest format allows it: safe to use as a path component.
fn plain_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A password or token in a URL: it is not ours to print or to keep.
fn has_secret(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    authority.rfind('@').is_some_and(|at| {
        // Over HTTP a lone user name is usually a token.
        scheme.starts_with("http") || authority[..at].contains(':')
    })
}

/// Let the user's own deletion succeed on directories a plugin made unreadable. Symlinks
/// are left alone.
fn make_writable(dir: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        make_writable(&entry.path());
    }
}

fn describe(state: &GrantState) -> String {
    match state {
        GrantState::Granted => "granted".to_string(),
        GrantState::Unconsented => "needs consent".to_string(),
        GrantState::Revoked => "revoked".to_string(),
        GrantState::Stale { added } => {
            let names: Vec<_> = added.iter().map(|p| p.to_string()).collect();
            format!("needs re-consent for {}", names.join(", "))
        }
    }
}

/// Every installed plugin that reaches `id`, directly or through others.
fn callers<'a>(id: &str, plugins: &'a BTreeMap<String, Manifest>) -> Vec<&'a str> {
    let mut found: Vec<&str> = vec![];
    let mut targets = vec![id.to_string()];
    while let Some(target) = targets.pop() {
        let wanted = Permission::PluginCall(target);
        for m in plugins.values() {
            if m.id != id
                && !found.contains(&m.id.as_str())
                && m.all_permissions().any(|p| *p == wanted)
            {
                found.push(&m.id);
                targets.push(m.id.clone());
            }
        }
    }
    found.sort_unstable();
    found
}

impl Manager {
    fn dirs(&self) -> &PluginDirs {
        &self.ctx.dirs
    }

    fn grants(&self) -> GrantStore {
        GrantStore::new(self.dirs().grants_file())
    }

    fn audit_log(&self) -> AuditLog {
        AuditLog::new(self.dirs().audit_file())
    }

    fn record(&self, id: &str, kind: Kind, detail: impl Into<String>) {
        let _ = self.audit_log().record(&Event::now(id, kind, detail));
    }

    fn registry(&self) -> Result<Registry, String> {
        if !self.dirs().manifests().is_dir() {
            return Ok(Registry::default());
        }
        let reserved: Vec<&str> = self.reserved.iter().map(String::as_str).collect();
        Registry::discover(&self.dirs().manifests(), &reserved)
            .map_err(|e| format!("cannot read manifests: {e}"))
    }

    fn manifest(&self, id: &str) -> Result<Manifest, String> {
        self.registry()?
            .plugins
            .remove(id)
            .ok_or_else(|| format!("no plugin '{id}' is installed"))
    }

    fn policy(&self, m: &Manifest, granted: &[Permission]) -> Result<Policy, String> {
        let ctx = PolicyContext {
            dirs: self.ctx.dirs.clone(),
            project_roots: self.ctx.project_roots.clone(),
            runtime_dir: self.ctx.runtime_dir.clone(),
        };
        Policy::for_plugin(m, granted, &ctx).map_err(|e| e.to_string())
    }

    /// Validate a manifest, ask for consent, and only then install it.
    pub fn install(
        &self,
        file: &Path,
        prompter: Option<&mut dyn Prompter>,
    ) -> Result<String, String> {
        let meta = std::fs::metadata(file).map_err(|e| format!("{}: {e}", file.display()))?;
        if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
            return Err(format!("{} is not a manifest file", file.display()));
        }
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let manifest = Manifest::from_json(&text).map_err(|e| e.to_string())?;
        if !entry_matches(&manifest)? {
            return Err("the binary does not match entry_sha256 in the manifest".to_string());
        }
        let installed = self.registry()?.plugins;
        for command in &manifest.commands {
            let taken = installed
                .values()
                .filter(|m| m.id != manifest.id)
                .any(|m| m.commands.iter().any(|c| c.name == command.name));
            if taken || self.reserved.contains(&command.name) {
                return Err(format!(
                    "command '{}' collides with a core command or another plugin",
                    command.name
                ));
            }
        }
        // Catch a grant the sandbox would refuse before asking the user about it.
        let asked: Vec<Permission> = manifest.all_permissions().cloned().collect();
        self.policy(&manifest, &asked)?;

        let chosen = self.consent(&manifest, &installed, prompter)?;
        // Never let a running daemon see the new binary with the old grant.
        self.grants()
            .forget(&manifest.id)
            .map_err(|e| format!("grant store: {e}"))?;
        let dir = self.dirs().manifests();
        ensure_private_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        write_private_atomic(&self.dirs().manifest_file(&manifest.id), text.as_bytes())
            .map_err(|e| format!("cannot install the manifest: {e}"))?;
        self.record(&manifest.id, Kind::Install, manifest.version.clone());
        self.apply(&manifest, &chosen)?;
        Ok(format!("Installed '{}'.{}", manifest.id, chosen.notes))
    }

    /// Ask again for everything an installed plugin requests.
    pub fn grant(&self, id: &str, prompter: Option<&mut dyn Prompter>) -> Result<String, String> {
        let manifest = self.manifest(id)?;
        if !entry_matches(&manifest)? {
            return Err("the binary does not match entry_sha256 in the manifest".to_string());
        }
        let installed = self.registry()?.plugins;
        let chosen = self.consent(&manifest, &installed, prompter)?;
        self.apply(&manifest, &chosen)?;
        Ok(format!("Granted '{id}'.{}", chosen.notes))
    }

    /// Permissions, then, for a plugin that may push or pull, the remotes it may reach.
    fn consent(
        &self,
        m: &Manifest,
        installed: &BTreeMap<String, Manifest>,
        mut prompter: Option<&mut dyn Prompter>,
    ) -> Result<Consent, String> {
        // Fail before asking anything if the answers could not be stored.
        self.grants()
            .load()
            .map_err(|e| format!("grant store: {e}"))?;
        let mut request = ConsentRequest::for_manifest(m).with_callees(m, installed);
        request.callers = callers(&m.id, installed)
            .into_iter()
            .map(str::to_string)
            .collect();
        request.replaces = installed
            .get(&m.id)
            .filter(|old| *old != m)
            .map(|old| old.version.clone());
        let permissions = match prompter {
            Some(ref mut p) => consent_or_fail(&request, Some(&mut **p)),
            None => consent_or_fail(&request, None),
        }
        .map_err(|e| e.to_string())?;
        let mut remotes = vec![];
        let mut notes = String::new();
        if permissions.contains(&Permission::Ws(WsPermission::GitWrite)) {
            if let Some(p) = prompter {
                let store = RemoteStore::new(self.dirs());
                let (found, skipped) = self.origins();
                for why in skipped {
                    notes += &format!("\nNo push or pull for {}", printable(&why));
                }
                for (root, repo, url) in found {
                    let before = store
                        .approved(&m.id, &root, &repo)
                        .map_err(|e| e.to_string())?;
                    if before.as_deref() == Some(url.as_str()) {
                        continue;
                    }
                    let project = root.display().to_string();
                    if p.confirm_remote(&project, &repo, &url, before.as_deref()) {
                        remotes.push((root, repo, url));
                    }
                }
            }
        }
        Ok(Consent {
            permissions,
            remotes,
            notes,
        })
    }

    /// The `origin` of every repository of every registered project that can be approved,
    /// and why the others cannot. Read with `git config --file`, which only parses the file.
    #[allow(clippy::type_complexity)]
    fn origins(&self) -> (Vec<(PathBuf, String, String)>, Vec<String>) {
        let mut found = vec![];
        let mut skipped = vec![];
        for root in &self.ctx.project_roots {
            let Ok(manager) = api::manager(root) else {
                continue;
            };
            let mut repos: Vec<_> = manager.config.repositories.iter().collect();
            repos.sort_by(|a, b| a.0.cmp(b.0));
            for (name, repo) in repos {
                let plain = name.len() <= 64
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
                if !plain {
                    skipped.push(format!("a repository with an unusual name: {name:.64}"));
                    continue;
                }
                let config = manager.resolve_bare_path(&repo.bare).join("config");
                let inside = config
                    .canonicalize()
                    .ok()
                    .zip(root.canonicalize().ok())
                    .is_some_and(|(c, r)| c.starts_with(r) && c.is_file());
                if !inside {
                    skipped.push(format!(
                        "'{name}': its repository is not inside the project"
                    ));
                    continue;
                }
                let out = Command::new("git")
                    .args(["config", "--no-includes", "--file"])
                    .arg(&config)
                    .args(["--get", "remote.origin.url"])
                    .output();
                let Ok(out) = out else { continue };
                let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if has_secret(&url) {
                    skipped.push(format!("'{name}': its URL contains a password or token"));
                } else if remote_port(&url).is_none() {
                    skipped.push(format!("'{name}': origin is not a plain network URL"));
                } else {
                    found.push((root.clone(), name.clone(), url));
                }
            }
        }
        (found, skipped)
    }

    /// Record what the user accepted.
    fn apply(&self, m: &Manifest, consent: &Consent) -> Result<(), String> {
        self.save_grant(m, &consent.permissions)?;
        let store = RemoteStore::new(self.dirs());
        if !consent
            .permissions
            .contains(&Permission::Ws(WsPermission::GitWrite))
        {
            return store.forget(&m.id).map_err(|e| e.to_string());
        }
        for (root, repo, url) in &consent.remotes {
            store
                .approve(&m.id, root, repo, url)
                .map_err(|e| format!("cannot record the remote: {e}"))?;
            self.record(&m.id, Kind::Grant, format!("remote {repo} {url}"));
        }
        Ok(())
    }

    fn save_grant(&self, m: &Manifest, chosen: &[Permission]) -> Result<(), String> {
        let now = Event::now(&m.id, Kind::Grant, "").ts;
        self.grants()
            .grant(m, chosen, now)
            .map_err(|e| format!("grant store: {e}"))?;
        let names: Vec<_> = chosen.iter().map(|p| p.to_string()).collect();
        self.record(&m.id, Kind::Grant, names.join(" "));
        Ok(())
    }

    /// Take single permissions back. Taking a required one disables the plugin.
    pub fn revoke(&self, id: &str, permissions: &[String]) -> Result<String, String> {
        let permissions = permissions
            .iter()
            .map(|p| p.parse::<Permission>().map_err(|e| e.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let removed = self
            .grants()
            .revoke(id, &permissions)
            .map_err(|e| e.to_string())?;
        if removed.is_empty() {
            return Err(format!("'{id}' was not granted any of those"));
        }
        if removed.contains(&Permission::Ws(WsPermission::GitWrite)) {
            RemoteStore::new(self.dirs())
                .forget(id)
                .map_err(|e| e.to_string())?;
        }
        let names: Vec<_> = removed.iter().map(|p| p.to_string()).collect();
        self.record(id, Kind::Revoke, names.join(" "));
        Ok(format!("Revoked from '{id}': {}", names.join(", ")))
    }

    /// Take everything back; the plugin stays installed.
    pub fn disable(&self, id: &str) -> Result<String, String> {
        self.grants().revoke_all(id).map_err(|e| e.to_string())?;
        RemoteStore::new(self.dirs())
            .forget(id)
            .map_err(|e| e.to_string())?;
        self.record(id, Kind::Revoke, "everything");
        Ok(format!(
            "Disabled '{id}'. `ws plugin grant {id}` enables it again."
        ))
    }

    /// Remove a plugin; delete its data only if `delete_data` says so. The manifest goes
    /// last, so that a run which fails part way can be repeated.
    pub fn uninstall(
        &self,
        id: &str,
        delete_data: impl FnOnce(&Path) -> bool,
    ) -> Result<String, String> {
        // A manifest too broken to load must still be removable.
        let listed = self.registry()?;
        let file = self.dirs().manifest_file(id);
        let known = listed.plugins.contains_key(id) || listed.problems.iter().any(|p| p.0 == file);
        if !known {
            return Err(format!("no plugin '{id}' is installed"));
        }
        let remove_manifest =
            || std::fs::remove_file(&file).map_err(|e| format!("cannot remove the manifest: {e}"));
        // Such a file name is not a plugin: nothing else belongs to it.
        if !plain_id(id) {
            remove_manifest()?;
            return Ok(format!("Removed {}.", file.display()));
        }
        self.grants().forget(id).map_err(|e| e.to_string())?;
        RemoteStore::new(self.dirs())
            .forget(id)
            .map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(self.dirs().config.join("plugin-bin").join(id));
        let _ = std::fs::remove_dir_all(self.dirs().data.join("sandbox").join(id));
        let data = self.dirs().plugin_data(id);
        let mut kept = String::new();
        if data.is_dir() {
            if delete_data(&data) {
                make_writable(&data);
                std::fs::remove_dir_all(&data)
                    .map_err(|e| format!("cannot delete {}: {e}", data.display()))?;
            } else {
                kept = format!("; kept {}", data.display());
            }
        }
        remove_manifest()?;
        self.record(id, Kind::Uninstall, "");
        Ok(format!("Uninstalled '{id}'{kept}."))
    }

    pub fn list(&self) -> Result<String, String> {
        let registry = self.registry()?;
        let grants = self.grants().load().map_err(|e| e.to_string())?;
        let mut out = String::new();
        for (id, m) in &registry.plugins {
            let state = evaluate(m, grants.get(id));
            out += &format!(
                "{id} {}  [{}]  risk: {}\n",
                m.version,
                describe(&state),
                m.risk().map_or("none", risk_label)
            );
            for c in &m.commands {
                out += &format!("    ws {} - {}\n", c.name, c.about);
            }
        }
        for (path, why) in &registry.problems {
            out += &format!("ignored: {}: {}\n", path.display(), printable(why));
        }
        if out.is_empty() {
            out = "No plugins installed.\n".to_string();
        }
        Ok(out)
    }

    pub fn status(&self, id: &str) -> Result<String, String> {
        let m = self.manifest(id)?;
        let installed = self.registry()?.plugins;
        let grant = self.grants().load().map_err(|e| e.to_string())?.remove(id);
        let binary = match entry_matches(&m) {
            Ok(true) => "matches".to_string(),
            Ok(false) => "DOES NOT MATCH entry_sha256".to_string(),
            Err(e) => e,
        };
        let join = |items: &[String]| match items.is_empty() {
            true => "none".to_string(),
            false => items.join(", "),
        };
        let strings = |p: &[Permission]| p.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let requested: Vec<Permission> = m.all_permissions().cloned().collect();
        let commands: Vec<String> = m.commands.iter().map(|c| c.name.clone()).collect();
        let called_by: Vec<String> = callers(id, &installed)
            .into_iter()
            .map(str::to_string)
            .collect();
        let last = self
            .audit_log()
            .read_all()
            .map_err(|e| e.to_string())?
            .into_iter()
            .rev()
            .find(|e| e.plugin == id && matches!(e.kind, Kind::Start | Kind::SandboxFailure))
            .map_or("never".to_string(), |e| {
                format!("{:?} at {}: {}", e.kind, e.ts, printable(&e.detail))
            });
        let remotes: String = RemoteStore::new(self.dirs())
            .list(id)
            .map_err(|e| e.to_string())?
            .iter()
            .map(|(root, repo, url)| {
                format!(
                    "  remote:     {}\n",
                    printable(&format!("{repo} in {root}: {url}"))
                )
            })
            .collect();
        Ok(format!(
            "{id} {} ({})\n  state:      {}\n  binary:     {} ({binary})\n  autostart:  {}\n  \
             requested:  {}\n  granted:    {}\n  commands:   {}\n  methods:    {}\n  \
             callable by: {}\n  last start: {last}\n{remotes}",
            m.version,
            m.name,
            describe(&evaluate(&m, grant.as_ref())),
            m.entry,
            m.autostart,
            join(&strings(&requested)),
            join(&strings(&grant.map(|g| g.granted).unwrap_or_default())),
            join(&commands),
            join(&m.rpc_methods),
            join(&called_by),
        ))
    }

    /// The last `limit` audit events, for one plugin or all.
    pub fn audit(&self, id: Option<&str>, limit: usize) -> Result<Vec<Event>, String> {
        let mut events = self.audit_log().read_all().map_err(|e| e.to_string())?;
        events.retain(|e| id.is_none_or(|id| e.plugin == id));
        let skip = events.len().saturating_sub(limit);
        Ok(events.split_off(skip))
    }

    /// Everything that would keep a plugin from running.
    pub fn doctor(&self) -> Vec<Check> {
        let check = |ok: bool, what: String| Check { ok, what };
        let support = check_support();
        let supported = support.is_ok();
        let mut checks = vec![match support {
            Ok(()) => check(
                true,
                "kernel sandbox (Landlock, user namespaces)".to_string(),
            ),
            Err(e) => check(false, e.to_string()),
        }];
        let registry = match self.registry() {
            Ok(r) => r,
            Err(e) => {
                checks.push(check(false, e));
                return checks;
            }
        };
        for (path, why) in &registry.problems {
            checks.push(check(
                false,
                format!("{}: {}", path.display(), printable(why)),
            ));
        }
        let grants = self.grants().load();
        if let Err(e) = &grants {
            checks.push(check(false, format!("grant store: {e}")));
        }
        for (id, m) in &registry.plugins {
            let grant = grants.as_ref().ok().and_then(|g| g.get(id));
            let state = evaluate(m, grant);
            // Switched off on purpose is not a fault.
            if state == GrantState::Revoked {
                checks.push(check(true, format!("{id}: disabled")));
                continue;
            }
            let problem = match entry_matches(m) {
                Err(e) => Some(e),
                Ok(false) => Some("binary does not match entry_sha256".to_string()),
                Ok(true) if state != GrantState::Granted => Some(describe(&state)),
                Ok(true) if !supported => Some("cannot run without the sandbox".to_string()),
                Ok(true) => {
                    let granted = grant.map(|g| g.granted.clone()).unwrap_or_default();
                    self.policy(m, &granted).err()
                }
            };
            checks.push(match problem {
                Some(why) => check(false, format!("{id}: {why}")),
                None => check(true, format!("{id}: ready")),
            });
        }
        checks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_and_path_like_ids_are_recognised() {
        for url in [
            "https://token@host/r",
            "https://u:p@host/r",
            "ssh://u:p@host/r",
        ] {
            assert!(has_secret(url), "{url}");
        }
        for url in ["https://host/r", "ssh://git@host/r", "git@host:o/r"] {
            assert!(!has_secret(url), "{url}");
        }
        assert!(plain_id("probe-2"));
        for id in ["..", ".", "", "a/b", "-a", "A"] {
            assert!(!plain_id(id), "{id}");
        }
    }
}
