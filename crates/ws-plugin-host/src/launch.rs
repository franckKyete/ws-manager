//! Start one plugin in its sandbox. The daemon's supervisor, `plugin.call` and the CLI all
//! go through [`prepare`], so there is one way in and no looser mode.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ws_plugin_api::protocol::MAX_LINE_BYTES;
use ws_plugin_api::{ErrorCode, Manifest, Permission, Response, RpcError, PROTOCOL_VERSION};

use crate::audit::{AuditLog, Event, Kind};
use crate::conn::{serve, spawn_writer, ConnInfo, Outbox, RequestHandler, OUTBOX_BYTES};
use crate::events::{allowed_events, Broker};
use crate::fsutil::create_private_dirs;
use crate::grants::{GrantState, GrantStore};
use crate::paths::PluginDirs;
use crate::policy::{Policy, PolicyContext};
use crate::sandbox::{check_support, confine};

const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
/// How long a `plugin.call` may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub enum SpawnError {
    /// Configuration problem: retrying will not help.
    Refused(String),
    /// Possibly transient.
    Failed(String),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::Refused(why) | Self::Failed(why)) = self;
        f.write_str(why)
    }
}

/// What the host knows that decides a plugin's sandbox.
pub struct LaunchContext {
    pub dirs: PluginDirs,
    pub project_roots: Vec<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
}

/// Why the plugin may run, or why it may not.
pub fn check_grant(dirs: &PluginDirs, m: &Manifest) -> Result<(), String> {
    let (state, _) = GrantStore::new(dirs.grants_file())
        .reconcile(m)
        .map_err(|e| format!("grant store: {e}"))?;
    let id = &m.id;
    match state {
        GrantState::Granted => Ok(()),
        GrantState::Unconsented => Err(format!("needs consent: run `ws plugin grant {id}`")),
        GrantState::Stale { added } => {
            let names: Vec<_> = added.iter().map(|p| p.to_string()).collect();
            Err(format!(
                "asks for more than was granted ({}); re-consent needed: run `ws plugin grant {id}`",
                names.join(", ")
            ))
        }
        GrantState::Revoked => Err("revoked".to_string()),
    }
}

/// Read the entry binary once, from one descriptor: a regular file of bounded size.
fn read_entry(path: &str) -> std::io::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        // Never block on a FIFO swapped in for the binary.
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_ENTRY_BYTES {
        return Err(std::io::Error::other(
            "not a regular file of a reasonable size",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_ENTRY_BYTES).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Whether the binary on disk is the one the manifest names.
pub fn entry_matches(m: &Manifest) -> Result<bool, String> {
    let bytes = read_entry(&m.entry).map_err(|e| format!("cannot read {}: {e}", m.entry))?;
    Ok(hex::encode(Sha256::digest(&bytes)) == m.entry_sha256)
}

/// Write the verified bytes where no plugin grant can reach, so what runs is exactly what
/// was hashed even if the original is swapped meanwhile.
fn verified_copy(dir: &Path, name: &std::ffi::OsStr, bytes: &[u8]) -> std::io::Result<PathBuf> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    create_private_dirs(dir)?;
    let path = dir.join(name);
    let tmp = dir.join(format!(
        ".{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
    drop(file);
    // A running older instance keeps its own inode, and concurrent launches do not clash.
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// Keep fd 3 occupied for good, so the exec-status pipe `Command` creates can never land on
/// the number the plugin's socket is moved to.
fn reserve_fd3() {
    static FD3: OnceLock<Option<File>> = OnceLock::new();
    FD3.get_or_init(|| File::open("/dev/null").ok());
}

/// A sandboxed, not yet started plugin, with its connection.
pub struct Prepared {
    pub cmd: Command,
    pub host_end: UnixStream,
    plugin_end: UnixStream,
    pub info: ConnInfo,
}

impl Prepared {
    /// Start it. Set stdio and arguments on `cmd` first.
    pub fn spawn(mut self) -> Result<(std::process::Child, UnixStream, ConnInfo), SpawnError> {
        let mut tries = 0;
        let child = loop {
            match self.cmd.spawn() {
                Ok(child) => break child,
                // Another thread forked while the verified copy was still open for writing.
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 50 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(SpawnError::Failed(e.to_string())),
            }
        };
        drop(self.plugin_end);
        Ok((child, self.host_end, self.info))
    }
}

pub fn prepare(ctx: &LaunchContext, m: &Manifest) -> Result<Prepared, SpawnError> {
    let refused = |e: &dyn std::fmt::Display| SpawnError::Refused(e.to_string());
    let failed = |e: &dyn std::fmt::Display| SpawnError::Failed(e.to_string());
    check_support().map_err(|e| refused(&e))?;
    let bytes =
        read_entry(&m.entry).map_err(|e| refused(&format!("cannot read {}: {e}", m.entry)))?;
    if hex::encode(Sha256::digest(&bytes)) != m.entry_sha256 {
        return Err(refused(
            &"binary does not match entry_sha256 in the manifest",
        ));
    }
    let record = GrantStore::new(ctx.dirs.grants_file())
        .load()
        .map_err(|e| refused(&e))?
        .remove(&m.id)
        .ok_or_else(|| refused(&"no grant"))?;
    if record.revoked {
        return Err(refused(&"revoked"));
    }
    let requested: Vec<Permission> = m.all_permissions().cloned().collect();
    let granted: Vec<Permission> = record
        .granted
        .into_iter()
        .filter(|p| requested.contains(p))
        .collect();

    let policy_ctx = PolicyContext {
        dirs: ctx.dirs.clone(),
        project_roots: ctx.project_roots.clone(),
        runtime_dir: ctx.runtime_dir.clone(),
    };
    let mut policy = Policy::for_plugin(m, &granted, &policy_ctx).map_err(|e| refused(&e))?;
    let copy_dir = ctx.dirs.config.join("plugin-bin").join(&m.id);
    let entry = Path::new(&m.entry);
    let name = entry
        .file_name()
        .ok_or_else(|| refused(&"entry has no file name"))?;
    let verified = verified_copy(&copy_dir, name, &bytes).map_err(|e| failed(&e))?;
    // What runs on the plugin's behalf gets its grants, not its private binary.
    let connection_policy = policy.clone();
    policy.read_exec.push(copy_dir);
    let data_dir = ctx.dirs.plugin_data(&m.id);
    let staging = ctx.dirs.data.join("sandbox").join(&m.id);
    create_private_dirs(&data_dir).map_err(|e| failed(&e))?;
    create_private_dirs(&staging).map_err(|e| failed(&e))?;

    reserve_fd3();
    let (host_end, plugin_end) = UnixStream::pair().map_err(|e| failed(&e))?;
    let mut cmd = Command::new(&verified);
    confine(&mut cmd, &policy, &staging).map_err(|e| refused(&e))?;
    cmd.env("WS_PLUGIN_NAME", &m.id)
        .env("WS_PLUGIN_PROTOCOL", PROTOCOL_VERSION.to_string())
        .env("WS_PLUGIN_DATA_DIR", &data_dir)
        // Resources shipped next to the binary are read from here.
        .env(
            "WS_PLUGIN_INSTALL_DIR",
            entry.parent().unwrap_or(Path::new("/")),
        );
    // Runs after the sandbox hook, which marks every descriptor close-on-exec.
    let fd = plugin_end.as_raw_fd();
    unsafe {
        cmd.pre_exec(move || {
            // dup2 onto itself would keep close-on-exec set.
            let r = if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, 3)
            };
            if r < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let events = allowed_events(m, &granted);
    Ok(Prepared {
        cmd,
        host_end,
        plugin_end,
        info: ConnInfo {
            id: m.id.clone(),
            granted,
            data_dir,
            policy: connection_policy,
            events,
            chain: vec![],
        },
    })
}

/// Serves a short-lived instance's connection on its own thread: processes it starts
/// through the host are tied to that thread, so they end with it.
struct Session<'a> {
    handler: &'a dyn RequestHandler,
    audit: Arc<AuditLog>,
    closing: Arc<AtomicBool>,
}

impl Session<'_> {
    /// Run `child` while serving it, until `wait` returns; then cut the connection.
    fn run<T>(
        &self,
        host_end: UnixStream,
        info: ConnInfo,
        call: Option<String>,
        wait: impl FnOnce(&std::sync::mpsc::Receiver<Option<Response>>) -> T,
    ) -> Result<T, SpawnError> {
        let failed = |e: std::io::Error| SpawnError::Failed(e.to_string());
        let outbox = Outbox::new(OUTBOX_BYTES);
        spawn_writer(host_end.try_clone().map_err(failed)?, Arc::clone(&outbox));
        let socket = host_end.try_clone().map_err(failed)?;
        let (tx, rx) = std::sync::mpsc::channel();
        Ok(std::thread::scope(|scope| {
            let ob = Arc::clone(&outbox);
            scope.spawn(move || {
                let reply = serve(
                    host_end,
                    info,
                    Arc::clone(&ob),
                    Arc::default(),
                    Arc::clone(&self.closing),
                    self.handler,
                    // Events go to the daemon's instance, not to this one.
                    Arc::new(Broker::default()),
                    Arc::clone(&self.audit),
                    call,
                );
                let _ = tx.send(reply);
                ob.close();
            });
            let result = wait(&rx);
            self.closing.store(true, Ordering::SeqCst);
            let _ = socket.shutdown(std::net::Shutdown::Both);
            outbox.close();
            result
        }))
    }
}

/// `plugin.call`: run a fresh instance of the callee, hand it one request, and return its
/// answer. A fresh instance makes the call stack exact, so cycles and depth are certain.
#[allow(clippy::too_many_arguments)]
pub fn call(
    ctx: &LaunchContext,
    m: &Manifest,
    chain: Vec<String>,
    method: &str,
    params: &Value,
    handler: &dyn RequestHandler,
    cancelled: &AtomicBool,
    log: &(dyn Fn(String) + Send + Sync),
) -> Result<Value, RpcError> {
    let unavailable = |e: SpawnError| RpcError::new(ErrorCode::Unavailable, e.to_string());
    let caller = chain.last().cloned().unwrap_or_default();
    let request = json!({"id": 1, "method": method, "params": params, "caller": caller});
    let request = format!("{request}\n");
    if request.len() > MAX_LINE_BYTES {
        return Err(RpcError::new(
            ErrorCode::MessageTooLarge,
            "the parameters are too large to pass on",
        ));
    }
    let mut prepared = prepare(ctx, m).map_err(unavailable)?;
    prepared.info.chain = chain;
    prepared
        .cmd
        .env("WS_PLUGIN_MODE", "call")
        .current_dir(&prepared.info.data_dir)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (mut child, host_end, info) = prepared.spawn().map_err(unavailable)?;
    let id = info.id.clone();
    let stderr = child.stderr.take();
    let session = Session {
        handler,
        audit: Arc::new(AuditLog::new(ctx.dirs.audit_file())),
        closing: Arc::default(),
    };
    let reply = std::thread::scope(|scope| {
        if let Some(stderr) = stderr {
            scope.spawn(|| crate::supervisor::forward_log(stderr, &id, log));
        }
        let reply = session.run(host_end, info, Some(request), |rx| {
            let deadline = Instant::now() + CALL_TIMEOUT;
            let reply = loop {
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(reply) => break Ok(reply),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break Ok(None),
                    Err(_) => {}
                }
                if cancelled.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    break Err(RpcError::new(ErrorCode::Timeout, "the call took too long"));
                }
            };
            // Before the session is torn down, so that nothing it is doing can linger.
            let _ = child.kill();
            let _ = child.wait();
            reply
        });
        let _ = child.kill();
        let _ = child.wait();
        reply
    });
    let reply = reply
        .map_err(unavailable)??
        .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, format!("{id} did not answer")))?;
    match reply.error {
        Some(error) => Err(error),
        None => Ok(reply.result.unwrap_or(Value::Null)),
    }
}

/// The last terminal signal received while a plugin command runs, plus [`FROM_TTY`] when
/// the kernel raised it for the whole foreground process group.
static SIGNAL: AtomicI32 = AtomicI32::new(0);
const FROM_TTY: i32 = 0x100;
/// How long a plugin that handles `SIGTERM` or `SIGHUP` gets to finish.
const STOP_GRACE: Duration = Duration::from_secs(5);
const GRANT_POLL: Duration = Duration::from_millis(500);

extern "C" fn note_signal(signal: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    // SAFETY: the kernel passes a valid siginfo to an `SA_SIGINFO` handler.
    let from_tty = unsafe { (*info).si_code } == libc::SI_KERNEL;
    SIGNAL.store(
        signal | if from_tty { FROM_TTY } else { 0 },
        Ordering::SeqCst,
    );
}

/// The signal handlers and terminal settings, put back when dropped.
struct Terminal {
    handlers: Vec<(i32, libc::sigaction)>,
    modes: Option<libc::termios>,
}

impl Terminal {
    fn take() -> Self {
        SIGNAL.store(0, Ordering::SeqCst);
        let mut handlers = vec![];
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGQUIT, libc::SIGHUP] {
            // SAFETY: plain data, filled by the kernel before it is read; the handler only
            // stores an integer.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(signal, std::ptr::null(), &mut old);
                // Ignored stays ignored, as under `nohup`; the plugin inherits that.
                if old.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                let mut new: libc::sigaction = std::mem::zeroed();
                new.sa_sigaction = note_signal as *const () as libc::sighandler_t;
                new.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
                libc::sigaction(signal, &new, std::ptr::null_mut());
                handlers.push((signal, old));
            }
        }
        // SAFETY: as above.
        let modes = unsafe {
            let mut modes: libc::termios = std::mem::zeroed();
            (libc::tcgetattr(0, &mut modes) == 0).then_some(modes)
        };
        Self { handlers, modes }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // SAFETY: restoring what `take` read.
        unsafe {
            for (signal, old) in &self.handlers {
                libc::sigaction(*signal, old, std::ptr::null_mut());
            }
            // A killed plugin may have left the terminal raw or silent.
            if let Some(modes) = &self.modes {
                libc::tcsetattr(0, libc::TCSANOW, modes);
            }
        }
    }
}

/// Wait for a plugin command, passing on signals and stopping it if its grant changes.
fn supervise(child: &mut Child, dirs: &PluginDirs, id: &str) -> Result<i32, String> {
    let grant = || GrantStore::new(dirs.grants_file()).load().ok()?.remove(id);
    let started_with = grant();
    let mut checked = Instant::now();
    let mut deadline: Option<(Instant, i32)> = None;
    let kill = |child: &mut Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code().unwrap_or(1)),
            Ok(None) => {}
            Err(e) => return Err(format!("wait: {e}")),
        }
        let noted = SIGNAL.swap(0, Ordering::SeqCst);
        let signal = noted & !FROM_TTY;
        if signal != 0 {
            if !handles(child.id(), signal) {
                kill(child);
                return Ok(128 + signal);
            }
            // The terminal already delivered its own signals to the plugin.
            if noted & FROM_TTY == 0 {
                // SAFETY: signalling our own child, which forwards to the plugin.
                unsafe { libc::kill(child.id() as i32, signal) };
            }
            if signal == libc::SIGTERM || signal == libc::SIGHUP {
                deadline.get_or_insert((Instant::now() + STOP_GRACE, signal));
            }
        }
        if let Some((at, signal)) = deadline {
            if Instant::now() >= at {
                kill(child);
                return Ok(128 + signal);
            }
        }
        if checked.elapsed() >= GRANT_POLL {
            checked = Instant::now();
            if grant() != started_with {
                kill(child);
                return Err("stopped: its grant changed".to_string());
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether the plugin, PID 1 inside its namespace, handles `signal`. The kernel drops
/// signals PID 1 has no handler for, so Ctrl-C would otherwise do nothing.
fn handles(waiter: u32, signal: i32) -> bool {
    let read = |path: String| std::fs::read_to_string(path).unwrap_or_default();
    let children = read(format!("/proc/{waiter}/task/{waiter}/children"));
    let Some(pid) = children.split_whitespace().next() else {
        return false;
    };
    let status = read(format!("/proc/{pid}/status"));
    ["SigCgt:", "SigIgn:"].iter().any(|key| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
            .is_some_and(|mask| mask & (1 << (signal - 1)) != 0)
    })
}

/// Run a plugin's CLI command on the user's terminal and return its exit code.
pub fn run_command(
    ctx: &LaunchContext,
    m: &Manifest,
    command: &str,
    args: &[String],
    cwd: &Path,
    handler: &dyn RequestHandler,
) -> Result<i32, String> {
    check_grant(&ctx.dirs, m)?;
    let mut prepared = prepare(ctx, m).map_err(|e| e.to_string())?;
    prepared
        .cmd
        .env("WS_PLUGIN_MODE", "command")
        .env("WS_PLUGIN_COMMAND", command)
        .args(args)
        // Kept if the path exists inside the sandbox, which grants nothing by itself: only
        // what the plugin was granted is visible there.
        .current_dir(cwd)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let audit = Arc::new(AuditLog::new(ctx.dirs.audit_file()));
    let _terminal = Terminal::take();
    let (mut child, host_end, info) = prepared.spawn().map_err(|e| e.to_string())?;
    let _ = audit.record(&Event::now(
        &m.id,
        Kind::Start,
        format!("command {command}"),
    ));
    let session = Session {
        handler,
        audit,
        closing: Arc::default(),
    };
    session
        .run(host_end, info, None, |_| {
            supervise(&mut child, &ctx.dirs, &m.id)
        })
        .map_err(|e| e.to_string())?
}
