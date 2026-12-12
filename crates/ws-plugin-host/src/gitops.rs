//! `git.push` and `git.pull` need the user's credentials, which a plugin must never reach.
//! Network git therefore runs with the user's rights, but only in a mirror that no plugin
//! can write, against a remote the user approved. Nothing from the project is read by it
//! except pack data that the plugin's own sandbox produced; everything that touches the
//! real repository stays in that sandbox.

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

use ws_plugin_api::{ErrorCode, RpcError};

use crate::fsutil::create_private_dirs;
use crate::ops::run;

fn err(message: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::Internal, message)
}

/// The TCP port a remote URL connects to. Only network transports are accepted: a local
/// path or a `transport::` helper would reach outside what the grants describe.
pub fn remote_port(url: &str) -> Option<u16> {
    // git and curl decode or cut these differently from us, so the port could differ.
    // Non-ASCII would let a look-alike host pass for another on the approval prompt.
    let odd = |c: char| !c.is_ascii_graphic() || "%#?\\".contains(c);
    if url.starts_with('-') || url.chars().any(odd) {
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
    let plain = !authority.contains(['/', '[', ']']) && !path.starts_with(':');
    (plain && !host.is_empty() && !host.starts_with('-')).then_some(22)
}

/// A bare repository of one approved remote, which only the host writes.
pub struct Mirror {
    pub path: PathBuf,
}

impl Mirror {
    pub fn open(path: PathBuf, closing: &AtomicBool) -> Result<Self, RpcError> {
        let mirror = Self { path };
        if !mirror.path.join("HEAD").is_file() {
            create_private_dirs(&mirror.path).map_err(|e| err(format!("git: {e}")))?;
            mirror.run(&["init", "--quiet", "--bare", "--template=", "."], closing)?;
        }
        Ok(mirror)
    }

    /// Run git in the mirror with the user's own configuration and credentials.
    pub fn run(&self, args: &[&str], closing: &AtomicBool) -> Result<String, RpcError> {
        let mut cmd = Command::new("git");
        cmd.args(["-c", "core.hooksPath=/dev/null"])
            // A redirect could leave the port the user granted.
            .args(["-c", "http.followRedirects=false"])
            .args(["-c", "protocol.ext.allow=never"])
            .args(args)
            .current_dir(&self.path)
            .env("GIT_DIR", &self.path)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        // Without a controlling terminal ssh cannot prompt on `/dev/tty`, which a plugin
        // command shares and could read the passphrase from first.
        // SAFETY: `setsid` is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| match libc::setsid() {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let (status, out, errors) = run(&mut cmd, closing)?;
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
    fn host_side_git_has_no_controlling_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let closing = AtomicBool::new(false);
        let mirror = Mirror::open(tmp.path().join("m.git"), &closing).unwrap();
        // The shell's session is git's own, which therefore has no terminal.
        let out = mirror
            .run(&["-c", "alias.stat=!cat /proc/$$/stat", "stat"], &closing)
            .unwrap();
        let session: i32 = out
            .rsplit(')')
            .next()
            .unwrap()
            .split_whitespace()
            .nth(3)
            .unwrap()
            .parse()
            .unwrap();
        // SAFETY: querying our own session.
        assert_ne!(session, unsafe { libc::getsid(0) });
    }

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
            "git@g\u{456}thub.com:o/r",
            "https://host/\u{202e}r",
            "git://127.0.0.1%3A29613/r",
            "http://127.0.0.1:29501#@x/r",
            "http://127.0.0.1:29501?@x/r",
            "ssh://host%3A2222/r",
            "[host:2222]:r",
            "https://",
        ] {
            assert_eq!(remote_port(url), None, "{url}");
        }
    }
}
