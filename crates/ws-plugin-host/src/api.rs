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
use sha2::{Digest, Sha256};
use ws_core::config::{ConfigLoader, DEFAULT_CONFIG_FILENAMES};
use ws_core::env::EnvEngine;
use ws_core::lifecycle::LifecycleState;
use ws_core::lock::WorkspaceLock;
use ws_core::{WorkspaceManager, WorkspaceMetadata};
use ws_plugin_api::session::{SessionClient, SessionRequest, SessionResponse};
use ws_plugin_api::{ErrorCode, Permission, Request, Response, RpcError, PROTOCOL_VERSION};

use crate::audit::{AuditLog, Event, Kind};
use crate::conn::{Caller, RequestHandler};
use crate::fsutil::create_private_dirs;
use crate::gitops::{remote_port, Mirror};
use crate::launch::{self, check_grant, LaunchContext};
use crate::ops::{argument, command_line, covers, run, Owned, Sandboxed};
use crate::paths::PluginDirs;
use crate::policy::Policy;
use crate::registry::Registry;
use crate::remotes::RemoteStore;
use crate::sandbox::confine;
use crate::supervisor::PluginStatus;

const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_GIT_OUTPUT: u64 = 1024 * 1024;
const SESSION_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LOG_CHARS: usize = 4096;
/// How many plugins deep a `plugin.call` chain may go.
pub const MAX_CALL_DEPTH: usize = 8;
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

fn is_oid(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit())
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
    /// The `ws` executable that performs mutations inside the caller's sandbox.
    pub ws: PathBuf,
    pub owned: Owned,
    /// `$XDG_RUNTIME_DIR`, which plugins started by `plugin.call` must not reach.
    pub runtime_dir: Option<PathBuf>,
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

    fn sandboxed(&self) -> Sandboxed<'_> {
        Sandboxed {
            dirs: &self.dirs,
            ws: &self.ws,
        }
    }

    /// Run a mutation as `ws` inside the caller's sandbox.
    fn mutate(&self, caller: &Caller, req: &Request, args: &[String]) -> Reply {
        let root = self.project(req)?;
        // Only running something in a workspace can be done without writing the project.
        let write = req.method != "workspace.exec" && req.method != "lifecycle.run";
        if !covers(caller.policy, &root, write) {
            let access = if write { "fs.write" } else { "fs.read" };
            return Err(err(
                ErrorCode::CapabilityDenied,
                format!("{} needs {access} on {}", req.method, root.display()),
            ));
        }
        manager(&root)?;
        let config = config_file(&root).ok_or_else(|| not_found("the project config"))?;
        self.sandboxed().ws(caller, &config, args)
    }

    /// `git.push` / `git.pull` of a workspace repository's branch with its approved remote.
    fn sync_remote(&self, caller: &Caller, req: &Request) -> Reply {
        let pull = req.method == "git.pull";
        let (m, meta, dir) = self.workspace(req)?;
        let root = m.config.project_root.clone();
        if !covers(caller.policy, &root, pull) {
            let access = if pull { "fs.write" } else { "fs.read" };
            return Err(err(
                ErrorCode::CapabilityDenied,
                format!("{} needs {access} on the project", req.method),
            ));
        }
        let repo = param(req, "repo")?;
        let spec = meta
            .repositories
            .get(repo)
            .ok_or_else(|| not_found(format!("repo '{repo}'")))?;
        let worktree =
            within(&dir.join(&spec.path), &dir).ok_or_else(|| not_found("its worktree"))?;
        let internal = |e: std::io::Error| err(ErrorCode::Internal, format!("git: {e}"));
        let url = RemoteStore::new(&self.dirs)
            .approved(&root, repo)
            .map_err(internal)?
            .ok_or_else(|| {
                err(
                    ErrorCode::CapabilityDenied,
                    format!(
                        "no approved remote for '{repo}': approve it with `ws plugin grant {}`",
                        caller.id
                    ),
                )
            })?;

        let wt = worktree.display().to_string();
        let read = |args: &[&str]| -> Result<String, RpcError> {
            let mut full = vec!["-C", wt.as_str()];
            full.extend(args);
            Ok(self
                .git(std::slice::from_ref(&root), &full)?
                .trim()
                .to_string())
        };
        let branch = read(&["symbolic-ref", "--short", "HEAD"])?;
        argument(&branch, "branch")?;
        let head = read(&["rev-parse", "--verify", "HEAD"])?;
        if !is_oid(&head) {
            return Err(err(ErrorCode::Internal, "git: unreadable HEAD"));
        }

        let key = format!("{}\0{repo}\0{url}", root.display());
        let name = hex::encode(Sha256::digest(key.as_bytes()));
        let mirror = Mirror::open(self.dirs.config.join("remotes").join(name), caller.closing)?;
        // The user's own `insteadOf` rules may rewrite the URL: check where it really goes.
        let actual = mirror.run(&["ls-remote", "--get-url", "--", &url], caller.closing)?;
        let port = remote_port(actual.trim()).ok_or_else(|| {
            err(
                ErrorCode::InvalidRequest,
                "the remote is not a network URL (https, http, ssh or git)",
            )
        })?;
        if !caller.granted.contains(&Permission::NetPort(port)) {
            return Err(err(
                ErrorCode::CapabilityDenied,
                format!("{} needs net:port:{port}", req.method),
            ));
        }

        let _lock = WorkspaceLock::acquire(&root, param(req, "workspace")?)
            .map_err(|e| err(ErrorCode::Conflict, e.to_string()))?;
        if pull {
            let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
            mirror.run(&["fetch", "--quiet", "--", &url, &refspec], caller.closing)?;
            self.merge(caller, &worktree, &mirror, &branch)?;
            let head = read(&["rev-parse", "--verify", "HEAD"])?;
            return Ok(json!({"branch": branch, "head": head}));
        }

        let refspec = "+refs/heads/*:refs/remotes/origin/*";
        mirror.run(
            &["fetch", "--quiet", "--prune", "--", &url, refspec],
            caller.closing,
        )?;
        let tips = mirror.run(
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/remotes/origin",
            ],
            caller.closing,
        )?;
        if !tips.lines().any(|tip| tip == head) {
            self.send_objects(caller, &root, &worktree, &mirror, &branch, &tips)?;
        }
        let refspec = format!("{head}:refs/heads/{branch}");
        mirror.run(&["push", "--quiet", "--", &url, &refspec], caller.closing)?;
        Ok(json!({"branch": branch, "head": head}))
    }

    /// Copy the branch's new objects into the mirror, as a bundle written by sandboxed git.
    fn send_objects(
        &self,
        caller: &Caller,
        root: &Path,
        worktree: &Path,
        mirror: &Mirror,
        branch: &str,
        tips: &str,
    ) -> Result<(), RpcError> {
        // Leave out what the remote already has, as far as this repository knows it.
        let wt = worktree.display().to_string();
        let mut known = vec!["-C", &wt, "rev-list", "--no-walk", "--ignore-missing"];
        let fixed = known.len();
        known.extend(tips.lines().filter(|t| is_oid(t)).take(200));
        let have = match known.len() == fixed {
            true => String::new(),
            false => self.git(&[root.to_path_buf()], &known)?,
        };
        let exclude: Vec<String> = have.lines().map(|oid| format!("^{oid}")).collect();

        let bundle = mirror.path.join(format!("incoming-{}.bundle", caller.id));
        let file = std::fs::File::create(&bundle)
            .map_err(|e| err(ErrorCode::Internal, format!("git: {e}")))?;
        let mut cmd = self
            .sandboxed()
            .command(caller, Path::new("/usr/bin/git"), worktree)?;
        cmd.args(["bundle", "create", "--quiet", "-"])
            .arg(format!("refs/heads/{branch}"))
            .args(&exclude)
            .stdout(file);
        let (status, _, errors) = run(&mut cmd, caller.closing)?;
        let result = if status == 0 {
            let path = bundle.display().to_string();
            mirror
                .run(&["bundle", "unbundle", &path], caller.closing)
                .map(drop)
        } else if errors.contains("empty bundle") {
            Ok(()) // the remote has it all, under another branch
        } else {
            let why = errors.lines().next().unwrap_or("cannot pack the branch");
            Err(err(ErrorCode::Internal, why))
        };
        let _ = std::fs::remove_file(&bundle);
        result
    }

    /// Fast-forward the worktree from the mirror, inside the sandbox: merging runs the
    /// repository's filters.
    fn merge(
        &self,
        caller: &Caller,
        worktree: &Path,
        mirror: &Mirror,
        branch: &str,
    ) -> Result<(), RpcError> {
        let mut policy = caller.policy.clone();
        policy.read_only.push(mirror.path.clone());
        let merging = Caller {
            id: caller.id,
            granted: caller.granted,
            policy: &policy,
            closing: caller.closing,
            chain: caller.chain,
        };
        let from = mirror.path.display().to_string();
        let tracking = format!("refs/remotes/origin/{branch}");
        for args in [
            &["fetch", "--quiet", "--no-tags", &from, &tracking][..],
            &["merge", "--quiet", "--ff-only", "FETCH_HEAD"][..],
        ] {
            let mut cmd =
                self.sandboxed()
                    .command(&merging, Path::new("/usr/bin/git"), worktree)?;
            cmd.args(args);
            let (status, _, errors) = run(&mut cmd, caller.closing)?;
            if status != 0 {
                let why = errors.lines().next().unwrap_or("git pull failed");
                return Err(err(ErrorCode::Conflict, why));
            }
        }
        Ok(())
    }

    /// `plugin.call`: ask another plugin to run one of the methods it declares.
    fn call(&self, caller: &Caller, req: &Request) -> Reply {
        let callee = param(req, "plugin")?;
        let method = param(req, "method")?;
        let wanted = Permission::PluginCall(callee.to_string());
        if !caller.granted.contains(&wanted) {
            let audit = AuditLog::new(self.dirs.audit_file());
            let _ = audit.record(&Event::now(caller.id, Kind::Denied, wanted.to_string()));
            return Err(err(
                ErrorCode::CapabilityDenied,
                format!("{wanted} not granted"),
            ));
        }
        let mut chain = caller.chain.to_vec();
        chain.push(caller.id.to_string());
        if chain.iter().any(|id| id == callee) {
            return Err(err(
                ErrorCode::Conflict,
                format!("call cycle: {} -> {callee}", chain.join(" -> ")),
            ));
        }
        if chain.len() > MAX_CALL_DEPTH {
            return Err(err(
                ErrorCode::Conflict,
                "plugin calls are nested too deeply",
            ));
        }
        let registry = Registry::discover(&self.dirs.manifests(), &[])
            .map_err(|e| err(ErrorCode::Internal, format!("manifests: {e}")))?;
        let manifest = registry
            .plugins
            .get(callee)
            .ok_or_else(|| not_found(format!("plugin '{callee}'")))?;
        if !manifest.rpc_methods.iter().any(|m| m == method) {
            return Err(err(
                ErrorCode::UnknownMethod,
                format!("{callee} does not declare '{method}'"),
            ));
        }
        check_grant(&self.dirs, manifest)
            .map_err(|why| err(ErrorCode::Unavailable, format!("{callee}: {why}")))?;
        let audit = AuditLog::new(self.dirs.audit_file());
        let detail = format!("{method} by {}", caller.id);
        let _ = audit.record(&Event::now(callee, Kind::Call, detail));
        let ctx = LaunchContext {
            dirs: self.dirs.clone(),
            project_roots: (self.roots)(),
            runtime_dir: self.runtime_dir.clone(),
        };
        launch::call(
            &ctx,
            manifest,
            chain,
            method,
            &req.params["params"],
            self,
            caller.closing,
            &*self.log,
        )
    }

    /// Start, stop, type into or watch a process.
    fn control(&self, caller: &Caller, req: &Request) -> Reply {
        let service = || param(req, "service").map(str::to_string);
        if req.method == "process.start" && !req.params["command"].is_null() {
            let (m, meta, dir) = self.workspace(req)?;
            let name = argument(param(req, "service")?, "service")?;
            let cwd = match req.params["repo"].as_str() {
                Some(repo) => {
                    let spec = meta
                        .repositories
                        .get(repo)
                        .ok_or_else(|| not_found(format!("repo '{repo}'")))?;
                    within(&dir.join(&spec.path), &dir).ok_or_else(|| not_found("its worktree"))?
                }
                None => dir.clone(),
            };
            if !covers(caller.policy, &m.config.project_root, false) {
                return Err(err(
                    ErrorCode::CapabilityDenied,
                    "process.start needs fs.read on the project",
                ));
            }
            let command: Vec<String> = serde_json::from_value(req.params["command"].clone())
                .map_err(|_| err(ErrorCode::InvalidRequest, "'command' must be a list"))?;
            self.sandboxed()
                .start(&self.owned, caller, name, &cwd, &command)?;
            return Ok(json!({}));
        }
        if req.method == "process.stop" && self.owned.stop(caller.id, param(req, "service")?) {
            return Ok(json!({}));
        }
        let ask = match req.method.as_str() {
            "process.start" | "process.restart" => SessionRequest::RestartService {
                service: service()?,
            },
            "process.stop" => SessionRequest::StopService {
                service: service()?,
            },
            "process.input" => SessionRequest::SendInput {
                service: service()?,
                data: param(req, "data")?.as_bytes().to_vec(),
            },
            "process.attach" => SessionRequest::RegisterViewer {
                viewer: caller.id.to_string(),
            },
            _ => SessionRequest::DetachViewer {
                viewer: caller.id.to_string(),
            },
        };
        // The session daemon accepts an unknown service silently for some requests.
        if let SessionRequest::RestartService { service }
        | SessionRequest::SendInput { service, .. } = &ask
        {
            if !self.services(req)?.iter().any(|s| s["name"] == *service) {
                return Err(not_found(format!("service '{service}'")));
            }
        }
        self.session(req, ask)?;
        Ok(json!({}))
    }

    fn dispatch(&self, caller: &Caller, req: &Request) -> Reply {
        let plugin = caller.id;
        if let Some(args) = command_line(req) {
            return self.mutate(caller, req, &args?);
        }
        match req.method.as_str() {
            "git.push" | "git.pull" => self.sync_remote(caller, req),
            "plugin.call" => self.call(caller, req),
            "process.start" | "process.stop" | "process.restart" | "process.input"
            | "process.attach" | "process.detach" => self.control(caller, req),
            // Registering widens what `${PROJECT_ROOTS}` covers for every plugin.
            "project.register" | "project.unregister" => Err(err(
                ErrorCode::Unavailable,
                "only the user can register projects",
            )),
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
            "process.list" => {
                // What the plugin started itself is listed even with no session running.
                let owned = self.owned.list(plugin);
                match self.services(req) {
                    Ok(mut services) => {
                        services.extend(owned);
                        Ok(json!(services))
                    }
                    Err(_) if !owned.is_empty() => Ok(json!(owned)),
                    Err(e) => Err(e),
                }
            }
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
    fn handle(&self, caller: &Caller, req: &Request) -> Response {
        match self.dispatch(caller, req) {
            Ok(result) => Response::ok(req.id, result),
            Err(e) => Response::err(req.id, e),
        }
    }

    fn release(&self, plugin: &str) {
        self.owned.release(plugin);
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
