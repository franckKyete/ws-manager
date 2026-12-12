//! `git.push` and `git.pull` need the user's credentials, which a plugin must never reach.
//! Network git therefore runs with the user's rights, but from a throwaway repository that
//! no plugin can write: only the objects of the real one are borrowed, so its config,
//! hooks and filters are never consulted. Everything that touches the real repository
//! stays in the plugin's sandbox.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use ws_plugin_api::{ErrorCode, RpcError};

use crate::fsutil::create_private_dirs;
use crate::ops::{capture, wait};

fn err(message: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::Internal, message)
}

/// The TCP port a remote URL connects to. Only network transports are accepted: a local
/// path or a `transport::` helper would reach outside what the grants describe.
pub fn remote_port(url: &str) -> Option<u16> {
    if url.starts_with('-') || url.chars().any(|c| c.is_control() || c == ' ') {
        return None;
    }
    if let Some((scheme, rest)) = url.split_once("://") {
        let default = match scheme {
            "https" => 443,
            "http" => 80,
            "ssh" => 22,
            "git" => 9418,
            _ => return None,
        };
        let authority = rest.split('/').next()?;
        let host = authority.rsplit('@').next()?;
        let after_host = match host.strip_prefix('[') {
            Some(v6) => v6.split_once(']')?.1,
            None => host.find(':').map_or("", |at| &host[at..]),
        };
        if host.is_empty() || host.starts_with(['-', ':']) {
            return None;
        }
        return match after_host.strip_prefix(':') {
            Some(port) => port.parse().ok().filter(|p| *p > 0),
            None => after_host.is_empty().then_some(default),
        };
    }
    // scp form: [user@]host:path
    let (authority, path) = url.split_once(':')?;
    let host = authority.rsplit('@').next()?;
    (!authority.contains('/')
        && !host.is_empty()
        && !host.starts_with('-')
        && !path.starts_with(':'))
    .then_some(22)
}

/// A bare repository that only the host can write, borrowing another's objects.
pub struct CleanRoom {
    pub path: PathBuf,
}

impl Drop for CleanRoom {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

impl CleanRoom {
    pub fn new(parent: &Path, objects: &Path, closing: &AtomicBool) -> Result<Self, RpcError> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        create_private_dirs(parent).map_err(|e| err(format!("git: {e}")))?;
        let room = Self {
            path: parent.join(format!(
                "{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst)
            )),
        };
        let _ = std::fs::remove_dir_all(&room.path);
        let path = room.path.display().to_string();
        room.run(
            &["init", "--quiet", "--bare", "--template=", &path],
            closing,
        )?;
        let info = room.path.join("objects/info");
        std::fs::create_dir_all(&info)
            .and_then(|_| {
                std::fs::write(info.join("alternates"), format!("{}\n", objects.display()))
            })
            .map_err(|e| err(format!("git: {e}")))?;
        Ok(room)
    }

    /// Run git in the room with the user's own configuration and credentials.
    pub fn run(&self, args: &[&str], closing: &AtomicBool) -> Result<String, RpcError> {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.hooksPath=/dev/null"])
            .args(["-c", "protocol.ext.allow=never"])
            .args(["-c", "protocol.file.allow=never"]);
        if args.first() != Some(&"init") {
            cmd.arg("--git-dir").arg(&self.path);
        }
        cmd.args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| err(format!("git: {e}")))?;
        let stdout = child.stdout.take().map(capture);
        let stderr = child.stderr.take().map(capture);
        let status = wait(&mut child, closing)?;
        let join = |t: Option<std::thread::JoinHandle<String>>| {
            t.and_then(|t| t.join().ok()).unwrap_or_default()
        };
        let (out, errors) = (join(stdout), join(stderr));
        if status != 0 {
            // git's messages can quote the URL, credentials included.
            let first = errors
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("git failed");
            let safe: Vec<&str> = first
                .split(' ')
                .map(|w| if w.contains('@') { "<url>" } else { w })
                .collect();
            return Err(err(safe.join(" ")));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_network_remotes_have_a_port() {
        for (url, port) in [
            ("https://github.com/o/r.git", 443),
            ("https://u:p@host:8443/r", 8443),
            ("http://host/r", 80),
            ("ssh://git@host/r", 22),
            ("ssh://git@[::1]:2222/r", 2222),
            ("git://127.0.0.1:9999/r", 9999),
            ("git@github.com:o/r.git", 22),
        ] {
            assert_eq!(remote_port(url), Some(port), "{url}");
        }
        for url in [
            "/srv/repo.git",
            "../repo",
            "file:///srv/repo",
            "ext::sh -c id",
            "ext::id",
            "--upload-pack=id",
            "ssh://-oProxyCommand=id/r",
            "git@-oProxyCommand=id:r",
            "https://host:0/r",
            "https://",
        ] {
            assert_eq!(remote_port(url), None, "{url}");
        }
    }
}
