//! The read side of the core API. Permissions are checked before a request gets here (see
//! `conn`); this module's own job is to never hand out more than a method promises, even
//! though the files it reads (configs, workspace metadata) may be writable by a plugin.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use ws_core::config::{ConfigLoader, DEFAULT_CONFIG_FILENAMES};
use ws_core::env::EnvEngine;
use ws_core::lifecycle::LifecycleState;
use ws_core::{WorkspaceManager, WorkspaceMetadata};
use ws_plugin_api::session::{SessionClient, SessionRequest, SessionResponse};
use ws_plugin_api::{ErrorCode, Permission, Request, Response, RpcError, PROTOCOL_VERSION};

use crate::conn::RequestHandler;
use crate::fsutil::create_private_dirs;
use crate::paths::PluginDirs;
use crate::policy::Policy;
use crate::sandbox::confine;
use crate::supervisor::PluginStatus;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_GIT_OUTPUT: u64 = 1024 * 1024;
const SESSION_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LOG_CHARS: usize = 4096;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_METADATA_BYTES: u64 = 256 * 1024;

pub type Roots = Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>;

type Reply = Result<Value, RpcError>;

fn err(code: ErrorCode, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message)
}

fn not_found(what: impl std::fmt::Display) -> RpcError {
    err(ErrorCode::NotFound, format!("{what} not found"))
}

fn param<'a>(req: &'a Request, name: &str) -> Result<&'a str, RpcError> {
    req.params[name]
        .as_str()
        .ok_or_else(|| err(ErrorCode::InvalidRequest, format!("'{name}' is required")))
}

/// Read a regular file of bounded size that really lives under `base`: project files may
/// be swapped by a plugin for symlinks, FIFOs or huge sparse files.
fn read_within(path: &Path, base: &Path, max: u64) -> Option<String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(within(path, base)?)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max {
        return None;
    }
    let mut text = String::new();
    file.take(max).read_to_string(&mut text).ok()?;
    Some(text)
}

/// A name that can only ever be one directory below its parent.
fn plain_name(name: &str) -> Result<&str, RpcError> {
    let mut parts = Path::new(name).components();
    // `@` is stripped by the core, which would turn `@..` into `..`.
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(_)), None) if !name.contains('/') && !name.starts_with('@') => {
            Ok(name)
        }
        _ => Err(err(
            ErrorCode::InvalidRequest,
            format!("'{name}' is not a plain name"),
        )),
    }
}

/// `path` with symlinks resolved, provided it stays under `base`.
fn within(path: &Path, base: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    path.starts_with(base.canonicalize().ok()?).then_some(path)
}

/// Drop `user:password@` from a URL.
fn without_credentials(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split('/').next().unwrap_or(rest);
            match authority.rfind('@') {
                Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
                None => url.to_string(),
            }
        }
        None => url.to_string(),
    }
}

/// The project's config file, if it has a current-format one.
pub(crate) fn config_file(root: &Path) -> Option<PathBuf> {
    DEFAULT_CONFIG_FILENAMES
        .iter()
        .map(|f| root.join(f))
        .find(|p| p.is_file() && !ConfigLoader::is_legacy_config_path(p))
}

/// Load a registered project. Errors never carry file content: the parser would quote
/// whatever a swapped file holds.
pub(crate) fn manager(root: &Path) -> Result<WorkspaceManager, RpcError> {
    let unreadable = || {
        err(
            ErrorCode::Internal,
            format!("cannot read the configuration of {}", root.display()),
        )
    };
    let file =
        config_file(root).ok_or_else(|| not_found(format!("config of {}", root.display())))?;
    read_within(&file, root, MAX_CONFIG_BYTES).ok_or_else(unreadable)?;
    let config = ConfigLoader::load_config(Some(&file), None, true).map_err(|_| unreadable())?;
    // The config names its workspaces directory: keep the API inside the project.
    if config.workspaces_dir.exists() && within(&config.workspaces_dir, root).is_none() {
        return Err(not_found("a workspaces directory inside the project"));
    }
    Ok(WorkspaceManager::new(config, None))
}

/// A workspace's metadata, only if it is a real directory directly in the workspaces
/// directory. The directory name is its name, whatever the file claims.
fn workspace_meta(m: &WorkspaceManager, name: &str) -> Option<(WorkspaceMetadata, PathBuf)> {
    plain_name(name).ok()?;
    let dir = m.get_workspace_dir(name);
    if !std::fs::symlink_metadata(&dir).ok()?.is_dir() {
        return None;
    }
    let text = ["workspace.yml", "workspace.yaml"]
        .iter()
        .find_map(|f| read_within(&dir.join(f), &dir, MAX_METADATA_BYTES))?;
    let mut meta = WorkspaceMetadata::from_yaml_str(&text).ok()?;
    meta.name = name.to_string();
    Some((meta, dir))
}

/// The workspaces of a project, by directory name.
pub(crate) fn workspaces(m: &WorkspaceManager) -> BTreeMap<String, WorkspaceMetadata> {
    std::fs::read_dir(&m.config.workspaces_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (meta, _) = workspace_meta(m, &name)?;
            Some((name, meta))
        })
        .collect()
}

/// The session socket of a workspace, only if it really lives inside the workspace.
pub(crate) fn session_socket(m: &WorkspaceManager, workspace: &str) -> Option<PathBuf> {
    within(
        &m.get_session_socket_path(workspace),
        &m.get_workspace_dir(workspace),
    )
}

pub struct CoreApi {
    pub dirs: PluginDirs,
    pub roots: Roots,
    pub status: Arc<Mutex<Vec<PluginStatus>>>,
    pub log: Arc<dyn Fn(String) + Send + Sync>,
}

impl CoreApi {
    /// The registered project named by the `project` parameter; optional if there is one.
    fn project(&self, req: &Request) -> Result<PathBuf, RpcError> {
        let roots = (self.roots)();
        match req.params["project"].as_str() {
            Some(p) => roots
                .into_iter()
                .find(|r| r == Path::new(p))
                .ok_or_else(|| not_found(format!("registered project '{p}'"))),
            None if roots.len() == 1 => Ok(roots[0].clone()),
            None => Err(err(
                ErrorCode::InvalidRequest,
                "'project' is required when there is not exactly one project",
            )),
        }
    }

    fn workspace(
        &self,
        req: &Request,
    ) -> Result<(WorkspaceManager, WorkspaceMetadata, PathBuf), RpcError> {
        let m = manager(&self.project(req)?)?;
        let name = plain_name(param(req, "workspace")?)?;
        let (meta, dir) =
            workspace_meta(&m, name).ok_or_else(|| not_found(format!("workspace '{name}'")))?;
        Ok((m, meta, dir))
    }

    /// Run read-only git in the plugin sandbox. Repository config can name programs
    /// (fsmonitor, filters) and a plugin may be able to write it, so git must not run with
    /// the user's rights.
    fn git(&self, visible: &[PathBuf], args: &[&str]) -> Result<String, RpcError> {
        let fail = |e: &dyn std::fmt::Display| err(ErrorCode::Internal, format!("git: {e}"));
        let scratch = self.dirs.data.join("sandbox").join("git-home");
        let staging = self.dirs.data.join("sandbox").join("git");
        create_private_dirs(&scratch).map_err(|e| fail(&e))?;
        create_private_dirs(&staging).map_err(|e| fail(&e))?;
        let mut policy = Policy::baseline(Path::new("/usr/bin"), &scratch);
        // Nothing persists between runs: a repository must not be able to leave a config
        // behind for the next one. HOME is the sandbox's private /tmp.
        policy.read_write.retain(|p| p != &scratch);
        policy.read_only.extend(visible.iter().cloned());
        let mut cmd = Command::new("/usr/bin/git");
        confine(&mut cmd, &policy, &staging).map_err(|e| fail(&e))?;
        cmd.args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("HOME", "/tmp")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| fail(&e))?;
        let stdout = child.stdout.take().ok_or_else(|| fail(&"no output"))?;
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = stdout.take(MAX_GIT_OUTPUT).read_to_end(&mut out);
            out
        });
        let deadline = Instant::now() + GIT_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|e| fail(&e))? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err(ErrorCode::Timeout, "git took too long"));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        let out = reader.join().unwrap_or_default();
        if !status.success() {
            return Err(fail(&status));
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Worktree and bare repository of a workspace repo, both checked to be where they
    /// claim to be.
    fn worktree(&self, req: &Request) -> Result<(PathBuf, PathBuf), RpcError> {
        let (m, meta, dir) = self.workspace(req)?;
        let repo = param(req, "repo")?;
        let spec = meta
            .repositories
            .get(repo)
            .ok_or_else(|| not_found(format!("repo '{repo}'")))?;
        let worktree =
            within(&dir.join(&spec.path), &dir).ok_or_else(|| not_found("its worktree"))?;
        Ok((worktree, self.bare(&m, repo)?))
    }

    fn bare(&self, m: &WorkspaceManager, repo: &str) -> Result<PathBuf, RpcError> {
        let config = m
            .config
            .repositories
            .get(repo)
            .ok_or_else(|| not_found(format!("repo '{repo}'")))?;
        within(&m.resolve_bare_path(&config.bare), &m.config.project_root)
            .ok_or_else(|| not_found("its bare repository inside the project"))
    }

    fn git_status(&self, worktree: &Path, bare: &Path) -> Result<Value, RpcError> {
        let visible = [worktree.to_path_buf(), bare.to_path_buf()];
        let dir = worktree.display().to_string();
        let status = self.git(&visible, &["-C", &dir, "status", "--short"])?;
        let branch = self.git(&visible, &["-C", &dir, "rev-parse", "--abbrev-ref", "HEAD"])?;
        Ok(json!({"branch": branch.trim(), "status": status}))
    }

    fn session(&self, req: &Request, ask: SessionRequest) -> Result<SessionResponse, RpcError> {
        let (m, meta, _) = self.workspace(req)?;
        let unavailable = || err(ErrorCode::Unavailable, "no running session");
        let socket = session_socket(&m, &meta.name).ok_or_else(unavailable)?;
        match SessionClient::new(socket, SESSION_TIMEOUT).request(&ask) {
            Ok(SessionResponse::Error { message }) => Err(err(ErrorCode::NotFound, message)),
            Ok(r) => Ok(r),
            Err(_) => Err(unavailable()),
        }
    }

    fn services(&self, req: &Request) -> Result<Vec<Value>, RpcError> {
        match self.session(req, SessionRequest::GetState)? {
            SessionResponse::State { mut services } => {
                services.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(services.into_iter().map(|s| json!(s)).collect())
            }
            _ => Err(err(ErrorCode::Internal, "unexpected session reply")),
        }
    }

    fn screen(&self, req: &Request, offset: usize) -> Reply {
        let service = param(req, "service")?.to_string();
        let ask = match offset {
            0 => SessionRequest::GetScreen { service },
            _ => SessionRequest::GetScrollback { service, offset },
        };
        match self.session(req, ask)? {
            SessionResponse::Screen { lines, offset } => {
                Ok(json!({"lines": lines, "offset": offset}))
            }
            _ => Err(err(ErrorCode::Internal, "unexpected session reply")),
        }
    }

    fn env(&self, req: &Request) -> Reply {
        let (m, meta, _) = self.workspace(req)?;
        let repo = param(req, "repo")?;
        let config = m
            .config
            .repositories
            .get(repo)
            .ok_or_else(|| not_found(format!("repo '{repo}'")))?;
        // Plugins never see secrets: drop what is declared secret or private (as a map or
        // as a list of names), and mask what merely looks like one.
        let hidden: BTreeSet<&String> = [
            &m.config.secret_env,
            &m.config.private_env,
            &config.secret_env,
            &config.private_env,
        ]
        .iter()
        .flat_map(|map| map.keys())
        .chain(&m.config.secrets)
        .chain(&config.secrets)
        .collect();
        // Nor anything from the daemon's own environment.
        let resolved = EnvEngine::without_host_env(|| m.get_env_vars(&meta.name, repo, None, None));
        let env: BTreeMap<String, String> = resolved
            .into_iter()
            .filter(|(k, _)| !hidden.contains(k))
            .map(|(k, v)| {
                let v = EnvEngine::mask_secret_value(&k, &without_credentials(&v));
                (k, v)
            })
            .collect();
        Ok(json!(env))
    }

    fn plugins(&self) -> Vec<Value> {
        let status = self.status.lock().unwrap_or_else(|p| p.into_inner());
        status
            .iter()
            .map(|p| json!({"id": p.id, "state": p.state, "registered": p.registered}))
            .collect()
    }

    fn dispatch(&self, plugin: &str, req: &Request) -> Reply {
        match req.method.as_str() {
            "log.write" => {
                let line: String = param(req, "message")?
                    .chars()
                    .take(MAX_LOG_CHARS)
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                (self.log)(format!("[plugin:{plugin}] {line}"));
                Ok(json!({}))
            }
            "core.info" => Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "protocol": PROTOCOL_VERSION,
            })),
            "core.paths" => Ok(json!({"data_dir": self.dirs.plugin_data(plugin)})),
            "core.stats" => {
                let roots = (self.roots)();
                let count: usize = roots
                    .iter()
                    .filter_map(|r| manager(r).ok())
                    .map(|m| workspaces(&m).len())
                    .sum();
                Ok(json!({"projects": roots.len(), "workspaces": count}))
            }
            "project.list" => Ok(json!((self.roots)()
                .iter()
                .map(|r| json!({
                    "path": r,
                    "name": r.file_name().map(|n| n.to_string_lossy()),
                }))
                .collect::<Vec<_>>())),
            "project.get" => {
                let root = self.project(req)?;
                let m = manager(&root)?;
                let mut repos: Vec<_> = m.config.repositories.keys().collect();
                repos.sort();
                Ok(json!({
                    "path": root,
                    "workspaces_dir": m.config.workspaces_dir,
                    "repositories": repos,
                }))
            }
            "workspace.list" => {
                let m = manager(&self.project(req)?)?;
                Ok(json!(workspaces(&m).into_values().collect::<Vec<_>>()))
            }
            "workspace.get" => {
                let (_, meta, path) = self.workspace(req)?;
                Ok(json!({"metadata": meta, "path": path}))
            }
            "workspace.status" => {
                let (m, meta, dir) = self.workspace(req)?;
                let mut repos = BTreeMap::new();
                for (repo, spec) in &meta.repositories {
                    let state = match (within(&dir.join(&spec.path), &dir), self.bare(&m, repo)) {
                        (Some(worktree), Ok(bare)) => self.git_status(&worktree, &bare)?,
                        _ => json!({"status": "missing worktree"}),
                    };
                    repos.insert(repo, state);
                }
                Ok(json!(repos))
            }
            "repo.list" => {
                let m = manager(&self.project(req)?)?;
                let repos: BTreeMap<_, _> = m
                    .config
                    .repositories
                    .iter()
                    .map(|(name, r)| {
                        let info = json!({
                            "checkout": r.checkout,
                            "base_branch": r.base_branch,
                            "url": r.url.as_deref().map(without_credentials),
                            "port": r.port,
                        });
                        (name, info)
                    })
                    .collect();
                Ok(json!(repos))
            }
            "git.status" => {
                let (worktree, bare) = self.worktree(req)?;
                self.git_status(&worktree, &bare)
            }
            "git.branches" => {
                let m = manager(&self.project(req)?)?;
                let bare = self.bare(&m, param(req, "repo")?)?;
                let dir = bare.display().to_string();
                let out = self.git(
                    &[bare],
                    &[
                        "--git-dir",
                        &dir,
                        "for-each-ref",
                        "--format=%(refname:short)",
                        "refs/heads",
                    ],
                )?;
                Ok(json!(out.lines().collect::<Vec<_>>()))
            }
            "env.get" => self.env(req),
            "lifecycle.status" => {
                let (_, _, dir) = self.workspace(req)?;
                let state: LifecycleState =
                    read_within(&LifecycleState::path(&dir), &dir, MAX_METADATA_BYTES)
                        .and_then(|text| serde_json::from_str(&text).ok())
                        .unwrap_or_default();
                Ok(json!(state.records))
            }
            "plugin.list" => Ok(json!(self.plugins())),
            "plugin.info" => {
                let id = param(req, "id")?;
                self.plugins()
                    .into_iter()
                    .find(|p| p["id"] == id)
                    .ok_or_else(|| not_found(format!("plugin '{id}'")))
            }
            "process.list" => Ok(json!(self.services(req)?)),
            "process.get" | "process.state" => {
                let service = param(req, "service")?;
                let found = self
                    .services(req)?
                    .into_iter()
                    .find(|s| s["name"] == service)
                    .ok_or_else(|| not_found(format!("service '{service}'")))?;
                Ok(found)
            }
            "process.output" | "process.screen" => self.screen(req, 0),
            "process.scrollback" => {
                let offset = req.params["offset"].as_u64().unwrap_or(0);
                self.screen(req, usize::try_from(offset).unwrap_or(usize::MAX))
            }
            method => Err(err(
                ErrorCode::Unavailable,
                format!("'{method}' is not implemented yet"),
            )),
        }
    }
}

impl RequestHandler for CoreApi {
    fn handle(&self, plugin: &str, _: &[Permission], req: &Request) -> Response {
        match self.dispatch(plugin, req) {
            Ok(result) => Response::ok(req.id, result),
            Err(e) => Response::err(req.id, e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_climb_out_of_their_directory() {
        assert!(plain_name("feature-x").is_ok());
        for bad in [
            "..", ".", "", "a/b", "/etc", "../x", "x/", "a/..", "@..", "@x",
        ] {
            assert!(plain_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn repo_urls_lose_their_credentials() {
        for (given, shown) in [
            (
                "https://u:tok@example.com/r.git",
                "https://example.com/r.git",
            ),
            ("https://example.com/a@b.git", "https://example.com/a@b.git"),
            ("git@example.com:o/r.git", "git@example.com:o/r.git"),
        ] {
            assert_eq!(without_credentials(given), shown);
        }
    }
}
