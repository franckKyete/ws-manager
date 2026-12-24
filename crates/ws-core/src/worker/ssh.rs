use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use russh::client::{self, Handle, Msg};
use russh::keys::agent::client::AgentClient;
use russh::keys::known_hosts::{check_known_hosts_path, learn_known_hosts_path};
use russh::keys::{load_secret_key, HashAlg, PrivateKeyWithHashAlg, PublicKey};
use russh::{Channel, ChannelMsg, ChannelStream};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

use crate::errors::{Result, WSError};
use crate::worker::ssh_config::{default_known_hosts_path, ResolvedSshTarget};

pub const REMOTE_PATH_EXPORT: &str =
    "export PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/usr/local/bin:$PATH\"";

#[derive(Debug, Clone)]
pub enum HostKeyPolicy {
    KnownHosts { path: PathBuf, allow_tofu: bool },
    AcceptAny,
}

impl Default for HostKeyPolicy {
    fn default() -> Self {
        match default_known_hosts_path() {
            Some(path) => Self::KnownHosts {
                path,
                allow_tofu: true,
            },
            None => Self::AcceptAny,
        }
    }
}

pub struct WsClientHandler {
    host: String,
    port: u16,
    policy: HostKeyPolicy,
}

/// Check `known_hosts`, tolerating lines with newer OpenSSH key algorithms that
/// `ssh-key` does not yet recognize (e.g. OpenSSH 10's `ssh-mldsa44-ed25519`).
fn check_known_hosts_tolerating_unknown_keys(
    host: &str,
    port: u16,
    server_public_key: &PublicKey,
    path: &Path,
) -> std::result::Result<bool, russh::keys::Error> {
    match check_known_hosts_path(host, port, server_public_key, path) {
        Ok(matched) => Ok(matched),
        Err(e @ russh::keys::Error::KeyChanged { .. }) => Err(e),
        Err(orig_err) => {
            let Ok(contents) = std::fs::read_to_string(path) else {
                return Err(orig_err);
            };
            let mut filtered = String::with_capacity(contents.len());
            let mut skipped_any = false;
            for line in contents.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    filtered.push_str(line);
                    filtered.push('\n');
                    continue;
                }
                let mut parts = trimmed.split_whitespace();
                let first = match parts.next() {
                    Some(p) => p,
                    None => continue,
                };
                // Skip optional @cert-authority / @revoked marker before host patterns
                let key_type = if first.starts_with('@') {
                    parts.next(); // host pattern
                    parts.next()
                } else {
                    parts.next()
                };
                let key_data = parts.next();
                if let (Some(kt), Some(kd)) = (key_type, key_data) {
                    let probe = format!("{} {}", kt, kd);
                    if PublicKey::from_openssh(&probe).is_ok() {
                        filtered.push_str(line);
                        filtered.push('\n');
                    } else {
                        skipped_any = true;
                    }
                } else {
                    skipped_any = true;
                }
            }
            if !skipped_any {
                return Err(orig_err);
            }
            let tmp_path = std::env::temp_dir().join(format!(
                "ws-known-hosts-{}-{}.tmp",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            if std::fs::write(&tmp_path, filtered.as_bytes()).is_err() {
                return Err(orig_err);
            }
            let res = check_known_hosts_path(host, port, server_public_key, &tmp_path);
            let _ = std::fs::remove_file(&tmp_path);
            res
        }
    }
}

impl client::Handler for WsClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        match &self.policy {
            HostKeyPolicy::AcceptAny => Ok(true),
            HostKeyPolicy::KnownHosts { path, allow_tofu } => {
                if !path.exists() {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path);
                }

                match check_known_hosts_tolerating_unknown_keys(
                    &self.host,
                    self.port,
                    server_public_key,
                    path,
                ) {
                    Ok(true) => Ok(true),
                    Ok(false) => {
                        if !allow_tofu || !io::stdin().is_terminal() {
                            eprintln!(
                                "SSH host key for [{}:{}] is not in '{}' (non-interactive session; refusing connection).",
                                self.host,
                                self.port,
                                path.display()
                            );
                            return Ok(false);
                        }
                        let fp = server_public_key.fingerprint(HashAlg::Sha256);
                        eprint!(
                            "The authenticity of host '{}:{}' can't be established.\n{} key fingerprint is {}.\nAre you sure you want to continue connecting (yes/no)? ",
                            self.host,
                            self.port,
                            server_public_key.algorithm().as_str(),
                            fp
                        );
                        let _ = io::stderr().flush();
                        let mut answer = String::new();
                        if io::stdin().read_line(&mut answer).is_err() {
                            return Ok(false);
                        }
                        let ans = answer.trim().to_ascii_lowercase();
                        if ans == "yes" || ans == "y" {
                            if let Err(e) =
                                learn_known_hosts_path(&self.host, self.port, server_public_key, path)
                            {
                                eprintln!(
                                    "Warning: failed to persist host key to '{}': {}",
                                    path.display(),
                                    e
                                );
                            }
                            Ok(true)
                        } else {
                            Ok(false)
                        }
                    }
                    Err(russh::keys::Error::KeyChanged { line }) => {
                        eprintln!(
                            "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED for '{}:{}' (known_hosts line {})! Refusing connection.",
                            self.host, self.port, line
                        );
                        Ok(false)
                    }
                    Err(e) => {
                        eprintln!(
                            "SSH known_hosts verification failed for '{}:{}' ({}); refusing connection.",
                            self.host, self.port, e
                        );
                        Ok(false)
                    }
                }
            }
        }
    }
}

pub struct SshSession {
    handle: Arc<Handle<WsClientHandler>>,
    _jump_handles: Vec<Arc<Handle<WsClientHandler>>>,
}

impl SshSession {
    pub async fn connect(target: &ResolvedSshTarget, policy: HostKeyPolicy) -> Result<Self> {
        let mut jump_handles: Vec<Arc<Handle<WsClientHandler>>> = Vec::new();
        let mut prev_handle: Option<Arc<Handle<WsClientHandler>>> = None;

        for jump in &target.proxy_jump {
            let h = connect_one(jump, prev_handle.as_ref(), policy.clone()).await?;
            let arc_h = Arc::new(h);
            jump_handles.push(arc_h.clone());
            prev_handle = Some(arc_h);
        }

        let handle = connect_one(target, prev_handle.as_ref(), policy).await?;
        Ok(Self {
            handle: Arc::new(handle),
            _jump_handles: jump_handles,
        })
    }

    pub fn handle(&self) -> Arc<Handle<WsClientHandler>> {
        self.handle.clone()
    }

    pub async fn exec_capture(&self, command: &str) -> Result<(i32, String, String)> {
        let mut channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(|e| WSError::Ssh(format!("Failed to open SSH channel: {}", e)))?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| WSError::Ssh(format!("Failed to exec remote command: {}", e)))?;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code: i32 = 0;

        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                ChannelMsg::ExtendedData { data, ext } => {
                    if ext == 1 {
                        stderr.extend_from_slice(&data);
                    }
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    exit_code = exit_status as i32;
                }
                ChannelMsg::Eof | ChannelMsg::Close => {}
                _ => {}
            }
        }

        Ok((
            exit_code,
            String::from_utf8_lossy(&stdout).to_string(),
            String::from_utf8_lossy(&stderr).to_string(),
        ))
    }

    pub async fn exec_streaming(&self, command: &str, interactive_pty: bool) -> Result<i32> {
        let (rc, _) = self.exec_streaming_with_tail(command, interactive_pty).await?;
        Ok(rc)
    }

    /// Stream command output live to the terminal while retaining the last 16 KiB of
    /// stdout/stderr for post-failure diagnostics.
    pub async fn exec_streaming_with_tail(
        &self,
        command: &str,
        interactive_pty: bool,
    ) -> Result<(i32, String)> {
        let channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(|e| WSError::Ssh(format!("Failed to open SSH channel: {}", e)))?;

        let use_pty = interactive_pty && io::stdout().is_terminal() && io::stdin().is_terminal();
        if use_pty {
            let (cols, rows) = crossterm::terminal::size().unwrap_or((120, 40));
            let term = std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".to_string());
            channel
                .request_pty(false, &term, cols as u32, rows as u32, 0, 0, &[])
                .await
                .map_err(|e| WSError::Ssh(format!("Failed to allocate remote PTY: {}", e)))?;
        }

        channel
            .exec(true, command)
            .await
            .map_err(|e| WSError::Ssh(format!("Failed to exec remote command: {}", e)))?;

        if use_pty {
            run_interactive_pty_loop(channel).await
        } else {
            run_non_interactive_stream_loop(channel).await
        }
    }

    pub async fn open_agent_stream(&self, ws_bin: &str) -> Result<ChannelStream<Msg>> {
        let channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(|e| WSError::Ssh(format!("Failed to open agent SSH channel: {}", e)))?;
        let cmd = format!(
            "{} && {} _worker-agent",
            REMOTE_PATH_EXPORT,
            shell_escape(ws_bin)
        );
        channel
            .exec(true, cmd.as_str())
            .await
            .map_err(|e| WSError::Ssh(format!("Failed to start remote '{}': {}", cmd, e)))?;
        Ok(channel.into_stream())
    }

    pub async fn forward_local_port(
        &self,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<(u16, tokio::task::JoinHandle<()>)> {
        self.forward_local_port_on("127.0.0.1", local_port, remote_host, remote_port)
            .await
    }

    pub async fn forward_local_port_on(
        &self,
        bind_addr: &str,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
    ) -> Result<(u16, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind((bind_addr, local_port))
            .await
            .map_err(|e| {
                WSError::Ssh(format!(
                    "Failed to bind local port {}:{}: {}",
                    bind_addr, local_port, e
                ))
            })?;
        let bound_port = listener.local_addr()?.port();
        let handle = self.handle.clone();

        let task = tokio::spawn(async move {
            loop {
                let (mut inbound, peer) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let h = handle.clone();
                let rhost = remote_host.clone();
                tokio::spawn(async move {
                    match h
                        .channel_open_direct_tcpip(
                            rhost,
                            remote_port as u32,
                            peer.ip().to_string(),
                            peer.port() as u32,
                        )
                        .await
                    {
                        Ok(channel) => {
                            let mut stream = channel.into_stream();
                            let _ = tokio::io::copy_bidirectional(&mut inbound, &mut stream).await;
                        }
                        Err(_) => {
                            let _ = inbound.shutdown().await;
                        }
                    }
                });
            }
        });

        Ok((bound_port, task))
    }

    pub async fn close(&self) {
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}

async fn connect_one(
    target: &ResolvedSshTarget,
    via_jump: Option<&Arc<Handle<WsClientHandler>>>,
    policy: HostKeyPolicy,
) -> Result<Handle<WsClientHandler>> {
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(15)),
        keepalive_max: 3,
        ..Default::default()
    });
    let handler = WsClientHandler {
        host: target.hostname.clone(),
        port: target.port,
        policy,
    };

    let mut session = match via_jump {
        Some(jump_handle) => {
            let jump_channel = jump_handle
                .channel_open_direct_tcpip(&target.hostname, target.port as u32, "127.0.0.1", 0)
                .await
                .map_err(|e| {
                    WSError::Ssh(format!(
                        "ProxyJump channel to {}:{} failed: {}",
                        target.hostname, target.port, e
                    ))
                })?;
            client::connect_stream(config, jump_channel.into_stream(), handler)
                .await
                .map_err(|e| {
                    WSError::Ssh(format!(
                        "SSH handshake over ProxyJump to {}:{} failed: {}",
                        target.hostname, target.port, e
                    ))
                })?
        }
        None => client::connect(config, (target.hostname.as_str(), target.port), handler)
            .await
            .map_err(|e| {
                WSError::Ssh(format!(
                    "Failed to connect to {}@{}:{}: {}",
                    target.user, target.hostname, target.port, e
                ))
            })?,
    };

    authenticate_session(&mut session, target).await?;
    Ok(session)
}

async fn authenticate_session(
    session: &mut Handle<WsClientHandler>,
    target: &ResolvedSshTarget,
) -> Result<()> {
    // 1. Try ssh-agent first
    if let Ok(mut agent) = AgentClient::connect_env().await {
        if let Ok(identities) = agent.request_identities().await {
            for pubkey in identities {
                let res = session
                    .authenticate_publickey_with(&target.user, pubkey, None, &mut agent)
                    .await;
                if matches!(res, Ok(client::AuthResult::Success)) {
                    return Ok(());
                }
            }
        }
    }

    // 2. Try configured/default identity files
    let best_hash = session
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten();

    for key_path in &target.identity_files {
        if !key_path.is_file() {
            continue;
        }
        let key_pair = match load_secret_key(key_path, None) {
            Ok(k) => k,
            Err(_) => {
                if !io::stdin().is_terminal() {
                    continue;
                }
                let prompt = format!("Enter passphrase for key '{}': ", key_path.display());
                let pass = match rpassword::prompt_password(&prompt) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                match load_secret_key(key_path, Some(&pass)) {
                    Ok(k) => k,
                    Err(_) => continue,
                }
            }
        };

        let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key_pair), best_hash);
        let res = session
            .authenticate_publickey(&target.user, key_with_alg)
            .await;
        if matches!(res, Ok(client::AuthResult::Success)) {
            return Ok(());
        }
    }

    Err(WSError::Ssh(format!(
        "SSH authentication failed for {}@{}:{} (tried ssh-agent and {} identity file(s))",
        target.user,
        target.hostname,
        target.port,
        target.identity_files.len()
    )))
}

const TAIL_CAPTURE_MAX_BYTES: usize = 16 * 1024;

fn append_tail(buf: &mut Vec<u8>, chunk: &[u8]) {
    buf.extend_from_slice(chunk);
    if buf.len() > TAIL_CAPTURE_MAX_BYTES {
        let drop_n = buf.len() - TAIL_CAPTURE_MAX_BYTES;
        buf.drain(..drop_n);
    }
}

async fn run_non_interactive_stream_loop(mut channel: Channel<Msg>) -> Result<(i32, String)> {
    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    let mut exit_code: i32 = 0;
    let mut tail = Vec::new();

    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { data } => {
                append_tail(&mut tail, &data);
                let _ = stdout.write_all(&data).await;
                let _ = stdout.flush().await;
            }
            ChannelMsg::ExtendedData { data, ext } => {
                if ext == 1 {
                    append_tail(&mut tail, &data);
                    let _ = stderr.write_all(&data).await;
                    let _ = stderr.flush().await;
                }
            }
            ChannelMsg::ExitStatus { exit_status } => {
                exit_code = exit_status as i32;
            }
            ChannelMsg::Eof | ChannelMsg::Close => {}
            _ => {}
        }
    }
    Ok((exit_code, String::from_utf8_lossy(&tail).to_string()))
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> Option<Self> {
        crossterm::terminal::enable_raw_mode().ok().map(|()| Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[cfg(unix)]
struct NonBlockingStdinGuard {
    fd: std::os::unix::io::RawFd,
    orig_flags: libc::c_int,
}

#[cfg(unix)]
impl NonBlockingStdinGuard {
    fn enter() -> io::Result<Self> {
        let fd = libc::STDIN_FILENO;
        let orig_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if orig_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        let res = unsafe { libc::fcntl(fd, libc::F_SETFL, orig_flags | libc::O_NONBLOCK) };
        if res < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, orig_flags })
    }
}

#[cfg(unix)]
impl Drop for NonBlockingStdinGuard {
    fn drop(&mut self) {
        unsafe {
            libc::fcntl(self.fd, libc::F_SETFL, self.orig_flags);
        }
    }
}

#[cfg(unix)]
async fn run_interactive_pty_loop(mut channel: Channel<Msg>) -> Result<(i32, String)> {
    let _raw_guard = RawModeGuard::enter();
    let _nonblock_guard = NonBlockingStdinGuard::enter()?;
    // SAFETY: STDIN_FILENO remains valid and open for the duration of this loop,
    // and `stdin_fd` is dropped before `_nonblock_guard` restores original flags.
    let stdin_fd = unsafe { tokio::io::unix::AsyncFd::register(io::stdin()) }
        .map_err(|e| WSError::Ssh(format!("Failed to register stdin for async I/O: {}", e)))?;

    let mut stdout = tokio::io::stdout();
    let mut stdin_buf = [0u8; 1024];
    let mut stdin_eof = false;
    let mut exit_code: i32 = 0;
    let mut tail = Vec::new();

    let mut sigwinch =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();

    loop {
        let sigwinch_fut = async {
            if let Some(ref mut s) = sigwinch {
                s.recv().await
            } else {
                std::future::pending::<Option<()>>().await
            }
        };

        let stdin_ready_fut = async {
            if stdin_eof {
                std::future::pending::<io::Result<tokio::io::unix::AsyncFdReadyGuard<'_, io::Stdin>>>()
                    .await
            } else {
                stdin_fd.readable().await
            }
        };

        tokio::select! {
            msg = channel.wait() => {
                match msg {
                    Some(ChannelMsg::Data { data }) => {
                        append_tail(&mut tail, &data);
                        let _ = stdout.write_all(&data).await;
                        let _ = stdout.flush().await;
                    }
                    Some(ChannelMsg::ExtendedData { data, .. }) => {
                        append_tail(&mut tail, &data);
                        let _ = stdout.write_all(&data).await;
                        let _ = stdout.flush().await;
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = exit_status as i32;
                    }
                    Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
            ready = stdin_ready_fut => {
                match ready {
                    Ok(mut guard) => {
                        match guard.try_io(|_| {
                            let n = unsafe {
                                libc::read(
                                    libc::STDIN_FILENO,
                                    stdin_buf.as_mut_ptr() as *mut libc::c_void,
                                    stdin_buf.len(),
                                )
                            };
                            if n < 0 {
                                Err(io::Error::last_os_error())
                            } else {
                                Ok(n as usize)
                            }
                        }) {
                            Ok(Ok(0)) => {
                                let _ = channel.eof().await;
                                stdin_eof = true;
                            }
                            Ok(Ok(n)) => {
                                if channel.data(&stdin_buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                            Ok(Err(_)) => break,
                            Err(_would_block) => {}
                        }
                    }
                    Err(_) => break,
                }
            }
            _ = sigwinch_fut => {
                if let Ok((cols, rows)) = crossterm::terminal::size() {
                    let _ = channel.window_change(cols as u32, rows as u32, 0, 0).await;
                }
            }
        }
    }

    Ok((exit_code, String::from_utf8_lossy(&tail).to_string()))
}

#[cfg(not(unix))]
async fn run_interactive_pty_loop(channel: Channel<Msg>) -> Result<(i32, String)> {
    run_non_interactive_stream_loop(channel).await
}

pub fn shell_escape(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | ':' | '@' | '%' | '+' | '='))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_known_hosts_tolerates_unknown_key_types_and_still_detects_mismatch() {
        let pub1_str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIC7Z2T8yxIe8n7S77JQj88KmjKAONvqdV8NZr+8EXUL4";
        let pub2_str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        let pub1 = PublicKey::from_openssh(pub1_str).unwrap();
        let pub2 = PublicKey::from_openssh(pub2_str).unwrap();

        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        writeln!(tmp, "64.177.51.164 {}", pub1_str).unwrap();
        // Simulate OpenSSH 10 post-quantum host key line that ssh-key 0.6 doesn't recognize
        writeln!(
            tmp,
            "64.177.51.164 ssh-mldsa44-ed25519 AAAAE3NzaC1tbGRzYTQ0LWVkMjU1MTkAAA=="
        )
        .unwrap();
        tmp.flush().unwrap();

        // Matching key must succeed despite the unknown algorithm line
        let matched = check_known_hosts_tolerating_unknown_keys(
            "64.177.51.164",
            22,
            &pub1,
            tmp.path(),
        )
        .unwrap();
        assert!(matched);

        // Different key for the same host must still be rejected as KeyChanged
        let err = check_known_hosts_tolerating_unknown_keys(
            "64.177.51.164",
            22,
            &pub2,
            tmp.path(),
        )
        .unwrap_err();
        assert!(matches!(err, russh::keys::Error::KeyChanged { .. }));
    }
}
