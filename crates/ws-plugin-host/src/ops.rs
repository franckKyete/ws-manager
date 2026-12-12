//! Everything that changes something. Nothing here runs with the user's rights: a mutation
//! is the `ws` command run *inside the calling plugin's own sandbox*, so the kernel holds it
//! to the plugin's `fs`, `net` and `exec` grants, along with every hook it triggers.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use ws_plugin_api::{ErrorCode, Request, RpcError};

use crate::conn::Caller;
use crate::fsutil::create_private_dirs;
use crate::paths::PluginDirs;
use crate::policy::Policy;
use crate::sandbox::confine;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_OUTPUT: u64 = 64 * 1024;
const MAX_OWNED: usize = 16;

fn err(code: ErrorCode, message: impl Into<String>) -> RpcError {
    RpcError::new(code, message)
}

fn invalid(message: impl Into<String>) -> RpcError {
    err(ErrorCode::InvalidRequest, message)
}

/// A value that becomes a command-line argument: it must not read as an option.
pub(crate) fn argument<'a>(value: &'a str, what: &str) -> Result<&'a str, RpcError> {
    if value.is_empty() || value.starts_with('-') || value.chars().any(char::is_control) {
        return Err(invalid(format!("invalid {what}")));
    }
    Ok(value)
}

fn text<'a>(req: &'a Request, name: &str) -> Result<&'a str, RpcError> {
    let value = req.params[name]
        .as_str()
        .ok_or_else(|| invalid(format!("'{name}' is required")))?;
    argument(value, name)
}

fn optional<'a>(req: &'a Request, name: &str) -> Result<Option<&'a str>, RpcError> {
    match &req.params[name] {
        Value::Null => Ok(None),
        _ => text(req, name).map(Some),
    }
}

fn list(req: &Request, name: &str) -> Result<Vec<String>, RpcError> {
    match &req.params[name] {
        Value::Null => Ok(vec![]),
        value => serde_json::from_value(value.clone())
            .map_err(|_| invalid(format!("'{name}' must be a list of strings"))),
    }
}

fn flag(req: &Request, name: &str) -> bool {
    req.params[name].as_bool().unwrap_or(false)
}

fn workspace(req: &Request) -> Result<String, RpcError> {
    let name = text(req, "workspace")?.trim_start_matches('@');
    if name.contains('/') || name == ".." || name == "." {
        return Err(invalid("invalid workspace name"));
    }
    Ok(format!("@{}", argument(name, "workspace")?))
}

fn repo(name: &str) -> Result<String, RpcError> {
    let name = argument(name.trim_start_matches('%'), "repo")?;
    Ok(format!("%{name}"))
}

/// The `ws` arguments for a method, or `None` if the method is not a `ws` command.
pub fn command_line(req: &Request) -> Option<Result<Vec<String>, RpcError>> {
    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }
    let build = || -> Result<Vec<String>, RpcError> {
        let mut args = match req.method.as_str() {
            "project.init" => {
                let mut args = words(&["init", "--yes"]);
                for url in list(req, "urls")? {
                    args.push(argument(&url, "url")?.to_string());
                }
                args
            }
            "project.add" => words(&["add", "--yes", text(req, "url")?]),
            "project.fetch" => words(&["fetch"]),
            "project.sync" => words(&["sync"]),
            "workspace.create" => {
                let mut args = words(&["create", &workspace(req)?, "--no-tmux", "--yes"]);
                if let Some(base) = optional(req, "base")? {
                    args.push(format!("--target={base}"));
                }
                for spec in list(req, "repos")? {
                    args.push(repo(&spec)?);
                }
                args
            }
            "workspace.end" => {
                let mut args = words(&["end", &workspace(req)?, "--no-tmux"]);
                for (name, option) in [
                    ("force", "--force"),
                    ("no_merge", "--no-merge"),
                    ("delete_branch", "--delete-branch"),
                ] {
                    if flag(req, name) {
                        args.push(option.to_string());
                    }
                }
                args
            }
            "repo.add" => {
                let mut args =
                    words(&["repo", "add", &workspace(req)?, &repo(text(req, "repo")?)?]);
                if let Some(branch) = optional(req, "branch")? {
                    args.push(branch.to_string());
                }
                args.push("--yes".to_string());
                args
            }
            "repo.remove" => {
                let mut args = words(&[
                    "repo",
                    "remove",
                    &workspace(req)?,
                    &repo(text(req, "repo")?)?,
                ]);
                if flag(req, "delete_branch") {
                    args.push("--delete-branch".to_string());
                }
                args
            }
            "repo.lock" | "repo.unlock" => words(&[
                "repo",
                req.method.trim_start_matches("repo."),
                &workspace(req)?,
                &repo(text(req, "repo")?)?,
            ]),
            "env.sync" => words(&["env", &workspace(req)?, "--sync"]),
            "lifecycle.run" => {
                let stage = text(req, "stage")?.trim_start_matches('+');
                words(&["lifecycle", &workspace(req)?, "run", &format!("+{stage}")])
            }
            "workspace.exec" => {
                let command = list(req, "command")?;
                if command.is_empty() {
                    return Err(invalid("'command' is required"));
                }
                let mut args = words(&["exec", &workspace(req)?]);
                for name in list(req, "repos")? {
                    args.push(repo(&name)?);
                }
                args.push("--".to_string());
                args.extend(command);
                args
            }
            _ => unreachable!("filtered below"),
        };
        args.shrink_to_fit();
        Ok(args)
    };
    matches!(
        req.method.as_str(),
        "project.init"
            | "project.add"
            | "project.fetch"
            | "project.sync"
            | "workspace.create"
            | "workspace.end"
            | "repo.add"
            | "repo.remove"
            | "repo.lock"
            | "repo.unlock"
            | "env.sync"
            | "lifecycle.run"
            | "workspace.exec"
    )
    .then(build)
}

/// Whether the plugin's own grants reach `path`, for reading or writing.
pub fn covers(policy: &Policy, path: &Path, write: bool) -> bool {
    let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let read_only = policy.read_only.iter().filter(|_| !write);
    policy
        .read_write
        .iter()
        .chain(read_only)
        .any(|granted| path.starts_with(granted))
}

/// Processes started for plugins, which die with the plugin.
#[derive(Default)]
pub struct Owned {
    children: Mutex<HashMap<(String, String), Child>>,
}

impl Owned {
    fn lock(&self) -> MutexGuard<'_, HashMap<(String, String), Child>> {
        self.children.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The names and states of what `plugin` started.
    pub fn list(&self, plugin: &str) -> Vec<Value> {
        let mut found: Vec<(String, bool)> = self
            .lock()
            .iter_mut()
            .filter(|((owner, _), _)| owner == plugin)
            .map(|((_, name), c)| (name.clone(), matches!(c.try_wait(), Ok(None))))
            .collect();
        found.sort();
        found
            .into_iter()
            .map(|(name, running)| {
                let status = if running { "Running" } else { "Exited" };
                json!({"name": name, "status": status, "owner": plugin})
            })
            .collect()
    }

    /// Returns false if `plugin` has no process of that name.
    pub fn stop(&self, plugin: &str, name: &str) -> bool {
        let child = self.lock().remove(&(plugin.to_string(), name.to_string()));
        child.map(kill).is_some()
    }

    pub fn release(&self, plugin: &str) {
        let mut children = self.lock();
        let names: Vec<_> = children
            .keys()
            .filter(|(o, _)| o == plugin)
            .cloned()
            .collect();
        for key in names {
            if let Some(child) = children.remove(&key) {
                kill(child);
            }
        }
    }
}

/// Killing the sandbox's waiter takes everything inside it down.
fn kill(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs things inside a caller's sandbox.
pub struct Sandboxed<'a> {
    pub dirs: &'a PluginDirs,
    /// The `ws` executable.
    pub ws: &'a Path,
}

impl Sandboxed<'_> {
    pub(crate) fn command(
        &self,
        caller: &Caller,
        program: &Path,
        cwd: &Path,
    ) -> Result<Command, RpcError> {
        let fail = |e: &dyn std::fmt::Display| err(ErrorCode::Internal, format!("sandbox: {e}"));
        let staging = self.dirs.data.join("sandbox").join("exec");
        create_private_dirs(&staging).map_err(|e| fail(&e))?;
        let mut policy = caller.policy.clone();
        policy.read_exec.push(program.to_path_buf());
        let mut cmd = Command::new(program);
        confine(&mut cmd, &policy, &staging).map_err(|e| fail(&e))?;
        if let Some(home) = std::env::var_os("HOME") {
            // Only what is granted is visible there.
            cmd.env("HOME", home);
        }
        // Never prompt, and never run a repository's hooks.
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "core.hooksPath")
            .env("GIT_CONFIG_VALUE_0", "/dev/null")
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        Ok(cmd)
    }

    /// Run `ws <args>` for a project and report how it went.
    pub fn ws(&self, caller: &Caller, config: &Path, args: &[String]) -> Result<Value, RpcError> {
        let fail = |e: &dyn std::fmt::Display| err(ErrorCode::Internal, format!("ws: {e}"));
        let root = config.parent().unwrap_or(Path::new("/"));
        let ws = self.ws.canonicalize().map_err(|e| fail(&e))?;
        let mut cmd = self.command(caller, &ws, root)?;
        cmd.arg("--config").arg(config).args(args);
        let (status, stdout, stderr) = run(&mut cmd, caller.closing)?;
        Ok(json!({
            "exit_code": status,
            "stdout": stdout,
            "stderr": stderr,
        }))
    }

    /// Start a long-running process that belongs to the caller.
    pub fn start(
        &self,
        owned: &Owned,
        caller: &Caller,
        name: &str,
        cwd: &Path,
        command: &[String],
    ) -> Result<(), RpcError> {
        let program = command
            .first()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| invalid("'command' must start with an absolute program path"))?;
        let key = (caller.id.to_string(), name.to_string());
        let mut children = owned.lock();
        // Checked under the lock, so nothing can start once `release` has run.
        if caller.closing.load(Ordering::SeqCst) {
            return Err(err(ErrorCode::Unavailable, "the plugin is being stopped"));
        }
        children.retain(|_, c| matches!(c.try_wait(), Ok(None)));
        if children.contains_key(&key) {
            return Err(err(
                ErrorCode::Conflict,
                format!("'{name}' is already running"),
            ));
        }
        if children.keys().filter(|(o, _)| o == caller.id).count() >= MAX_OWNED {
            return Err(err(ErrorCode::Conflict, "too many running processes"));
        }
        let mut cmd = Command::new(&program);
        let staging = self.dirs.data.join("sandbox").join("exec");
        create_private_dirs(&staging)
            .map_err(|e| err(ErrorCode::Internal, format!("sandbox: {e}")))?;
        // Unlike `ws`, the program gets no rights of its own: it must already be granted.
        confine(&mut cmd, caller.policy, &staging)
            .map_err(|e| err(ErrorCode::Internal, format!("sandbox: {e}")))?;
        cmd.args(&command[1..])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = cmd
            .spawn()
            .map_err(|e| err(ErrorCode::CapabilityDenied, format!("cannot start: {e}")))?;
        children.insert(key, child);
        Ok(())
    }
}

/// Run to completion, with bounded output, a deadline and cancellation. A `stdout` the
/// caller redirected to a file is left alone.
pub(crate) fn run(
    cmd: &mut Command,
    closing: &AtomicBool,
) -> Result<(i32, String, String), RpcError> {
    let mut child = cmd
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| err(ErrorCode::Internal, format!("spawn: {e}")))?;
    let stdout = child.stdout.take().map(capture);
    let stderr = child.stderr.take().map(capture);
    let status = wait(&mut child, closing)?;
    let join = |t: Option<std::thread::JoinHandle<String>>| {
        t.and_then(|t| t.join().ok()).unwrap_or_default()
    };
    Ok((status, join(stdout), join(stderr)))
}

/// Keep the first part of a stream and drain the rest, so the writer never blocks.
fn capture(mut stream: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut kept = Vec::new();
        let _ = (&mut stream).take(MAX_OUTPUT).read_to_end(&mut kept);
        let _ = std::io::copy(&mut stream, &mut std::io::sink());
        String::from_utf8_lossy(&kept).into_owned()
    })
}

fn wait(child: &mut Child, cancelled: &AtomicBool) -> Result<i32, RpcError> {
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code().unwrap_or(-1)),
            Ok(None) => {}
            Err(e) => return Err(err(ErrorCode::Internal, format!("wait: {e}"))),
        }
        let timed_out = Instant::now() >= deadline;
        if timed_out || cancelled.load(Ordering::SeqCst) {
            // Host-side git leads its own session: take its ssh or helper with it.
            // SAFETY: signalling a process group that can only be our child's.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            return Err(match timed_out {
                true => err(ErrorCode::Timeout, "the command took too long"),
                false => err(ErrorCode::Unavailable, "the plugin is being stopped"),
            });
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, params: Value) -> Request {
        serde_json::from_value(json!({"id": 1, "method": method, "params": params})).unwrap()
    }

    fn line(method: &str, params: Value) -> Result<Vec<String>, RpcError> {
        command_line(&req(method, params)).expect("a ws command")
    }

    #[test]
    fn methods_map_to_ws_commands() {
        let p = json!({"workspace": "feat", "repos": ["app:topic"], "base": "main"});
        assert_eq!(
            line("workspace.create", p).unwrap(),
            [
                "create",
                "@feat",
                "--no-tmux",
                "--yes",
                "--target=main",
                "%app:topic"
            ]
        );
        let p = json!({"workspace": "@feat", "command": ["ls", "-la"]});
        assert_eq!(
            line("workspace.exec", p).unwrap(),
            ["exec", "@feat", "--", "ls", "-la"]
        );
        assert!(command_line(&req("project.register", json!({}))).is_none());
        assert!(command_line(&req("workspace.list", json!({}))).is_none());
    }

    #[test]
    fn arguments_cannot_smuggle_options_or_paths() {
        for params in [
            json!({"workspace": "--force"}),
            json!({"workspace": "@--force"}),
            json!({"workspace": "../x"}),
            json!({"workspace": ""}),
        ] {
            assert!(line("workspace.end", params.clone()).is_err(), "{params}");
        }
        assert!(line("project.add", json!({"url": "--upload-pack=x"})).is_err());
        let p = json!({"workspace": "f", "repo": "app", "branch": "-D"});
        assert!(line("repo.add", p).is_err());
    }
}
