//! Daemon-side supervision: spawn granted plugins into their sandbox, hand each its
//! socketpair on fd 3, back off on crashes, restart on grant changes, shut down cleanly.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest, Sha256};
use ws_plugin_api::permission::PROJECT_ROOTS;
use ws_plugin_api::{Manifest, Permission, PROTOCOL_VERSION};

use crate::audit::{AuditLog, Event, Kind};
use crate::conn::{
    serve, spawn_writer, Bucket, ConnInfo, NoApi, Outbox, RequestHandler, OUTBOX_BYTES,
};
use crate::events::{allowed_events, Broker};
use crate::fsutil::create_private_dirs;
use crate::grants::{Grant, GrantState, GrantStore};
use crate::paths::PluginDirs;
use crate::policy::{Policy, PolicyContext};
use crate::registry::Registry;
use crate::sandbox::{check_support, confine};

/// Crash backoff schedule: 1s, 2s, 5s, 10s, 30s, 60s.
pub const BACKOFF_SECS: [u64; 6] = [1, 2, 5, 10, 30, 60];
/// A run shorter than this counts as a rapid failure.
pub const RAPID: Duration = Duration::from_secs(60);
pub const MAX_RAPID_FAILURES: u32 = 5;
const DISCONNECT_GRACE: Duration = Duration::from_secs(1);
const MAX_LOG_LINE: u64 = 4096;
/// Sustained stderr lines per second and burst.
const LOG_RATE: (f64, f64) = (50.0, 500.0);
const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
/// How long a revoked or reconfigured plugin gets to wind down (its API access is cut at once).
const REVOKE_GRACE: Duration = Duration::from_secs(1);
const TERM_GRACE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    RetryAfter(Duration),
    Disable,
}

/// Pure crash-loop policy; time is passed in, so it is trivially testable.
#[derive(Debug, Default)]
pub struct Restart {
    rapid: u32,
}

impl Restart {
    pub fn on_exit(&mut self, ran_for: Duration) -> Decision {
        self.rapid = if ran_for >= RAPID { 1 } else { self.rapid + 1 };
        if self.rapid >= MAX_RAPID_FAILURES {
            return Decision::Disable;
        }
        let i = (self.rapid as usize - 1).min(BACKOFF_SECS.len() - 1);
        Decision::RetryAfter(Duration::from_secs(BACKOFF_SECS[i]))
    }

    pub fn reset(&mut self) {
        self.rapid = 0;
    }
}

pub struct SupervisorConfig {
    pub dirs: PluginDirs,
    /// The `ws` executable, which performs mutations inside a plugin's sandbox.
    pub ws: PathBuf,
    /// Core command names that plugins may not take.
    pub reserved: Vec<String>,
    pub project_roots: Vec<PathBuf>,
    pub runtime_dir: Option<PathBuf>,
    pub handler: Arc<dyn RequestHandler>,
    pub broker: Arc<Broker>,
    /// Kept current for `plugin.list`.
    pub status: Arc<Mutex<Vec<PluginStatus>>>,
    pub log: Arc<dyn Fn(String) + Send + Sync>,
    pub connect_timeout: Duration,
    pub grace: Duration,
}

impl SupervisorConfig {
    pub fn new(dirs: PluginDirs) -> Self {
        Self {
            dirs,
            ws: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/bin/ws")),
            reserved: vec![],
            project_roots: vec![],
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            handler: Arc::new(NoApi),
            broker: Arc::default(),
            status: Arc::default(),
            log: Arc::new(|m| eprintln!("{m}")),
            connect_timeout: Duration::from_secs(5),
            grace: Duration::from_secs(5),
        }
    }
}

struct Running {
    child: Child,
    outbox: Arc<Outbox>,
    socket: UnixStream,
    /// Set when the plugin is being stopped: no further requests are served.
    closing: Arc<AtomicBool>,
    registered: Arc<AtomicBool>,
    /// `plugin.registered` has been published.
    announced: bool,
    started: Instant,
    /// Set once the connection is gone while the process is still alive.
    disconnected: Arc<AtomicBool>,
    disconnected_at: Option<Instant>,
}

enum Phase {
    /// Not running, and not scheduled to: unconsented, revoked, stale, or just stopped.
    Idle(String),
    Running(Running),
    Backoff(Instant),
    Disabled(String),
}

struct Slot {
    manifest: Manifest,
    phase: Phase,
    restart: Restart,
    /// The grant record this slot was last evaluated against; `None` = not evaluated yet.
    seen: Option<Option<Grant>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStatus {
    pub id: String,
    pub state: String,
    pub pid: Option<u32>,
    pub registered: bool,
}

#[derive(Debug)]
enum SpawnError {
    /// Configuration problem: retrying will not help.
    Refused(String),
    /// Possibly transient: goes through crash backoff.
    Failed(String),
}

pub struct Supervisor {
    cfg: SupervisorConfig,
    grants: GrantStore,
    audit: Arc<AuditLog>,
    slots: BTreeMap<String, Slot>,
    /// `None` until first probed.
    unsupported: Option<Option<String>>,
    /// Keeps fd 3 occupied in the daemon, so the exec-status pipe `Command` creates can never
    /// land on the number the plugin's socket is moved to.
    _fd3: Option<File>,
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

/// Write the verified bytes where no plugin grant can reach, so what runs is exactly what
/// was hashed even if the original is swapped meanwhile.
fn verified_copy(dir: &Path, name: &std::ffi::OsStr, bytes: &[u8]) -> std::io::Result<PathBuf> {
    create_private_dirs(dir)?;
    let path = dir.join(name);
    // A still-running older instance keeps its own inode; never write into it.
    let _ = std::fs::remove_file(&path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&path)?;
    file.write_all(bytes)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o500))?;
    Ok(path)
}

fn wait_all(runs: &mut [(String, Running)], limit: Duration) {
    let deadline = Instant::now() + limit;
    while runs
        .iter_mut()
        .any(|(_, r)| matches!(r.child.try_wait(), Ok(None)))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Make sure the process is gone (killing the waiter kills the plugin) and that the
/// connection is dead in both directions, whatever happens to the process.
fn end(run: &mut Running) {
    run.closing.store(true, Ordering::SeqCst);
    if matches!(run.child.try_wait(), Ok(None)) {
        let _ = run.child.kill();
    }
    let _ = run.child.wait();
    run.outbox.close();
    let _ = run.socket.shutdown(std::net::Shutdown::Both);
}

/// Forward a plugin's stderr, line by line, without letting it grow memory, flood the
/// daemon log or inject terminal escapes into it.
fn forward_log(stderr: impl Read, id: &str, log: &(dyn Fn(String) + Send + Sync)) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    let mut bucket = Bucket::new(LOG_RATE);
    let mut dropped = 0u64;
    loop {
        buf.clear();
        match (&mut reader).take(MAX_LOG_LINE).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if !bucket.take(Instant::now()) {
                    dropped += 1;
                    continue;
                }
                if dropped > 0 {
                    log(format!("[plugin:{id}] ({dropped} lines suppressed)"));
                    dropped = 0;
                }
                let line = String::from_utf8_lossy(&buf)
                    .trim_end()
                    .replace(|c: char| c.is_control() && c != '\t', "?");
                log(format!("[plugin:{id}] {line}"));
            }
        }
    }
}

fn signal(child: &Child, sig: i32) {
    unsafe { libc::kill(child.id() as i32, sig) };
}

impl Supervisor {
    pub fn new(cfg: SupervisorConfig) -> Self {
        let grants = GrantStore::new(cfg.dirs.grants_file());
        let audit = Arc::new(AuditLog::new(cfg.dirs.audit_file()));
        Self {
            cfg,
            grants,
            audit,
            slots: BTreeMap::new(),
            unsupported: None,
            _fd3: File::open("/dev/null").ok(),
        }
    }

    fn log(&self, msg: String) {
        (self.cfg.log)(msg);
    }

    fn audit(&self, id: &str, kind: Kind, detail: impl Into<String>) {
        let _ = self.audit.record(&Event::now(id, kind, detail));
    }

    /// Reload manifests, then start every granted `autostart` plugin. If the sandbox
    /// cannot be enforced, no plugin starts at all (fail closed).
    pub fn start_all(&mut self, now: Instant) {
        self.reload();
        if self.slots.is_empty() {
            return;
        }
        let ids: Vec<_> = self.slots.keys().cloned().collect();
        for id in ids {
            self.try_start(&id, now);
        }
        self.publish_status();
    }

    fn sandbox_problem(&mut self) -> Option<String> {
        if self.unsupported.is_none() {
            self.unsupported = Some(check_support().err().map(|e| e.to_string()));
            if let Some(Some(why)) = &self.unsupported {
                self.log(format!("[plugins] disabled: {why}"));
            }
        }
        self.unsupported.clone().flatten()
    }

    fn reload(&mut self) {
        let dir = self.cfg.dirs.manifests();
        let reg = if dir.exists() {
            let reserved: Vec<&str> = self.cfg.reserved.iter().map(String::as_str).collect();
            match Registry::discover(&dir, &reserved) {
                Ok(r) => r,
                Err(e) => {
                    self.log(format!("[plugins] cannot read manifests: {e}"));
                    return;
                }
            }
        } else {
            Registry::default()
        };
        for (path, why) in &reg.problems {
            self.log(format!("[plugins] ignoring {}: {why}", path.display()));
        }
        let gone: Vec<_> = self
            .slots
            .keys()
            .filter(|k| !reg.plugins.contains_key(*k))
            .cloned()
            .collect();
        for id in gone {
            self.stop(&id);
            self.slots.remove(&id);
        }
        for (id, manifest) in reg.plugins {
            match self.slots.get(&id) {
                Some(slot) if slot.manifest == manifest => {}
                Some(_) => {
                    self.stop(&id);
                    let slot = self.slots.get_mut(&id).unwrap();
                    slot.manifest = manifest;
                    slot.restart.reset();
                    slot.seen = None;
                    slot.phase = Phase::Idle("manifest changed".into());
                }
                None => {
                    let phase = Phase::Idle("not started".into());
                    self.slots.insert(
                        id,
                        Slot {
                            manifest,
                            phase,
                            restart: Restart::default(),
                            seen: None,
                        },
                    );
                }
            }
        }
    }

    fn set_idle(&mut self, id: &str, why: impl Into<String>) {
        if let Some(s) = self.slots.get_mut(id) {
            s.phase = Phase::Idle(why.into());
        }
    }

    fn try_start(&mut self, id: &str, now: Instant) {
        let Some(slot) = self.slots.get(id) else {
            return;
        };
        if !slot.manifest.autostart {
            return;
        }
        let manifest = slot.manifest.clone();
        if let Some(why) = self.sandbox_problem() {
            return self.set_idle(id, format!("sandbox unsupported: {why}"));
        }
        let (state, upgrade) = match self.grants.reconcile(&manifest) {
            Ok(x) => x,
            Err(e) => return self.set_idle(id, format!("grant store: {e}")),
        };
        // Recorded after `reconcile`, which may itself rewrite the record.
        let record = self.grants.load().ok().and_then(|mut g| g.remove(id));
        if let Some(slot) = self.slots.get_mut(id) {
            slot.seen = Some(record);
        }
        if let Some(u) = upgrade {
            self.audit(
                id,
                Kind::Update,
                format!(
                    "{} -> {} ({} -> {})",
                    u.from_version, u.to_version, u.from_sha256, u.to_sha256
                ),
            );
        }
        match state {
            GrantState::Granted => match self.spawn(&manifest, now) {
                Ok(running) => {
                    self.audit(id, Kind::Start, format!("pid {}", running.child.id()));
                    self.slots.get_mut(id).unwrap().phase = Phase::Running(running);
                }
                Err(SpawnError::Refused(why)) => {
                    self.audit(id, Kind::SandboxFailure, why.clone());
                    self.log(format!("[plugin:{id}] not started: {why}"));
                    self.set_idle(id, why);
                }
                Err(SpawnError::Failed(why)) => {
                    self.log(format!("[plugin:{id}] failed to start: {why}"));
                    self.after_exit(id, now, Duration::ZERO);
                }
            },
            GrantState::Unconsented => {
                self.set_idle(id, format!("needs consent: run `ws plugin grant {id}`"))
            }
            GrantState::Stale { added } => {
                let names: Vec<_> = added.iter().map(|p| p.to_string()).collect();
                self.set_idle(
                    id,
                    format!(
                        "asks for more than was granted ({}); re-consent needed",
                        names.join(", ")
                    ),
                );
            }
            GrantState::Revoked => self.set_idle(id, "revoked"),
        }
    }

    fn spawn(&self, m: &Manifest, now: Instant) -> Result<Running, SpawnError> {
        let refused = |e: &dyn std::fmt::Display| SpawnError::Refused(e.to_string());
        let failed = |e: &dyn std::fmt::Display| SpawnError::Failed(e.to_string());
        let bytes =
            read_entry(&m.entry).map_err(|e| refused(&format!("cannot read {}: {e}", m.entry)))?;
        if hex::encode(Sha256::digest(&bytes)) != m.entry_sha256 {
            return Err(refused(
                &"binary does not match entry_sha256 in the manifest",
            ));
        }
        let record = self
            .grants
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

        let ctx = PolicyContext {
            dirs: self.cfg.dirs.clone(),
            project_roots: self.cfg.project_roots.clone(),
            runtime_dir: self.cfg.runtime_dir.clone(),
        };
        let mut policy = Policy::for_plugin(m, &granted, &ctx).map_err(|e| refused(&e))?;
        let copy_dir = self.cfg.dirs.config.join("plugin-bin").join(&m.id);
        let entry = Path::new(&m.entry);
        let name = entry
            .file_name()
            .ok_or_else(|| refused(&"entry has no file name"))?;
        let verified = verified_copy(&copy_dir, name, &bytes).map_err(|e| failed(&e))?;
        // What runs on the plugin's behalf gets its grants, not its private binary.
        let connection_policy = policy.clone();
        policy.read_exec.push(copy_dir);
        let data_dir = self.cfg.dirs.plugin_data(&m.id);
        let staging = self.cfg.dirs.data.join("sandbox").join(&m.id);
        create_private_dirs(&data_dir).map_err(|e| failed(&e))?;
        create_private_dirs(&staging).map_err(|e| failed(&e))?;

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
            )
            // Terminal signals to the daemon are not the plugin's: it is stopped by us.
            .process_group(0)
            .current_dir(&data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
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
        let mut child = cmd.spawn().map_err(|e| failed(&e))?;
        drop(plugin_end);

        let outbox = Outbox::new(OUTBOX_BYTES);
        let registered = Arc::new(AtomicBool::new(false));
        spawn_writer(
            host_end.try_clone().map_err(|e| failed(&e))?,
            Arc::clone(&outbox),
        );
        let events = allowed_events(m, &granted);
        let info = ConnInfo {
            policy: connection_policy,
            events,
            id: m.id.clone(),
            granted,
            data_dir,
        };
        let disconnected = Arc::new(AtomicBool::new(false));
        let closing = Arc::new(AtomicBool::new(false));
        let socket = host_end.try_clone().map_err(|e| failed(&e))?;
        let stop_flag = Arc::clone(&closing);
        let (ob, reg, gone) = (
            Arc::clone(&outbox),
            Arc::clone(&registered),
            Arc::clone(&disconnected),
        );
        let (handler, audit) = (Arc::clone(&self.cfg.handler), Arc::clone(&self.audit));
        let broker = Arc::clone(&self.cfg.broker);
        std::thread::spawn(move || {
            serve(
                host_end,
                info,
                Arc::clone(&ob),
                reg,
                stop_flag,
                handler,
                broker,
                audit,
            );
            ob.close();
            gone.store(true, Ordering::SeqCst);
        });
        if let Some(stderr) = child.stderr.take() {
            let (log, id) = (Arc::clone(&self.cfg.log), m.id.clone());
            std::thread::spawn(move || forward_log(stderr, &id, &*log));
        }
        Ok(Running {
            child,
            outbox,
            socket,
            closing,
            registered,
            announced: false,
            started: now,
            disconnected,
            disconnected_at: None,
        })
    }

    /// Graceful stop of one plugin.
    pub fn stop(&mut self, id: &str) {
        self.stop_many(&[id.to_string()], self.cfg.grace);
    }

    /// Stop several plugins against one shared deadline: cut their API access, send the
    /// shutdown notification, wait `grace`, SIGTERM, then SIGKILL.
    fn stop_many(&mut self, ids: &[String], grace: Duration) {
        let mut runs: Vec<(String, Running)> = vec![];
        for id in ids {
            let Some(slot) = self.slots.get_mut(id) else {
                continue;
            };
            if !matches!(slot.phase, Phase::Running(_)) {
                slot.phase = Phase::Idle("stopped".into());
                continue;
            }
            if let Phase::Running(run) =
                std::mem::replace(&mut slot.phase, Phase::Idle("stopped".into()))
            {
                run.closing.store(true, Ordering::SeqCst);
                let _ = run.outbox.push("{\"method\":\"shutdown\"}\n".into(), None);
                runs.push((id.clone(), run));
            }
        }
        wait_all(&mut runs, grace);
        for (_, run) in &mut runs {
            if matches!(run.child.try_wait(), Ok(None)) {
                signal(&run.child, libc::SIGTERM);
            }
        }
        wait_all(&mut runs, TERM_GRACE);
        for (id, mut run) in runs {
            end(&mut run);
            self.cfg.handler.release(&id);
            self.announce_gone(&id, &run);
            self.audit(&id, Kind::Stop, "stopped by host");
        }
    }

    fn announce_gone(&self, id: &str, run: &Running) {
        if run.announced {
            let params = json!({"plugin": id});
            self.cfg.broker.publish("plugin.disconnected", params, None);
        }
    }

    fn publish_status(&self) {
        let status = self.status();
        *self.cfg.status.lock().unwrap_or_else(|p| p.into_inner()) = status;
    }

    fn after_exit(&mut self, id: &str, now: Instant, ran_for: Duration) {
        let Some(slot) = self.slots.get_mut(id) else {
            return;
        };
        slot.phase = match slot.restart.on_exit(ran_for) {
            Decision::RetryAfter(d) => Phase::Backoff(now + d),
            Decision::Disable => Phase::Disabled(format!(
                "failed {MAX_RAPID_FAILURES} times in a row; fix it and run `ws plugin grant {id}` or `ws doctor`"
            )),
        };
        if let Phase::Disabled(why) = &slot.phase {
            let why = why.clone();
            self.log(format!("[plugin:{id}] disabled: {why}"));
        }
    }

    /// Advance supervision: reap exits, enforce the connect timeout and the outbox limit,
    /// and restart plugins whose backoff has elapsed.
    pub fn tick(&mut self, now: Instant) {
        let ids: Vec<_> = self.slots.keys().cloned().collect();
        for id in ids {
            let slot = self.slots.get_mut(&id).unwrap();
            match &mut slot.phase {
                Phase::Backoff(at) if now >= *at => self.try_start(&id, now),
                Phase::Running(run) => {
                    if !run.announced && run.registered.load(Ordering::SeqCst) {
                        run.announced = true;
                        let params = json!({"plugin": id});
                        self.cfg.broker.publish("plugin.registered", params, None);
                    }
                    let exited = run.child.try_wait().ok().flatten();
                    let stuck = !run.registered.load(Ordering::SeqCst)
                        && now.duration_since(run.started) > self.cfg.connect_timeout;
                    let flooded = run.outbox.overflowed();
                    if run.disconnected.load(Ordering::SeqCst) {
                        run.disconnected_at.get_or_insert(now);
                    }
                    // A plugin that is exiting closes its socket first: give it a moment.
                    let hung_up = run
                        .disconnected_at
                        .is_some_and(|t| now.duration_since(t) >= DISCONNECT_GRACE);
                    if exited.is_none() && !stuck && !flooded && !hung_up {
                        continue;
                    }
                    let ran_for = now.duration_since(run.started);
                    end(run);
                    self.cfg.handler.release(&id);
                    if run.announced {
                        let params = json!({"plugin": id});
                        self.cfg.broker.publish("plugin.disconnected", params, None);
                    }
                    let why = match exited {
                        Some(s) => format!("exited ({s})"),
                        None if flooded => "outbound queue overflow, restarting".to_string(),
                        None if stuck => "did not register in time".to_string(),
                        None => "closed its connection, restarting".to_string(),
                    };
                    self.audit(&id, Kind::Stop, why.clone());
                    self.log(format!("[plugin:{id}] {why}"));
                    self.after_exit(&id, now, ran_for);
                }
                _ => {}
            }
        }
        self.publish_status();
    }

    /// Re-evaluate after manifests or grants changed on disk: restart whatever lost or gained
    /// permissions, start what was just installed or granted, stop what was removed.
    pub fn refresh(&mut self, now: Instant) {
        self.reload();
        let records = match self.grants.load() {
            Ok(r) => r,
            Err(e) => {
                // Fail closed: without a readable grant store nothing may keep running.
                let ids: Vec<_> = self.slots.keys().cloned().collect();
                self.stop_many(&ids, REVOKE_GRACE);
                for id in ids {
                    self.set_idle(&id, format!("grant store: {e}"));
                    if let Some(slot) = self.slots.get_mut(&id) {
                        slot.seen = None; // re-evaluate once the store is readable again
                    }
                }
                return;
            }
        };
        let changed: Vec<_> = self
            .slots
            .iter()
            .filter(|(id, s)| s.seen != Some(records.get(*id).cloned()))
            .map(|(id, _)| id.clone())
            .collect();
        self.stop_many(&changed, REVOKE_GRACE);
        for id in &changed {
            let params = json!({"plugin": id});
            self.cfg.broker.publish("grant.changed", params, None);
        }
        for id in changed {
            if let Some(slot) = self.slots.get_mut(&id) {
                slot.restart.reset();
            }
            // Stopping took time: `now` must not predate the new process.
            self.try_start(&id, now.max(Instant::now()));
        }
    }

    /// The registered project roots changed: restart plugins whose grants expand them, and
    /// retry those that could not start for lack of one.
    pub fn set_project_roots(&mut self, roots: Vec<PathBuf>, now: Instant) {
        if roots == self.cfg.project_roots {
            return;
        }
        self.cfg.project_roots = roots;
        let ids: Vec<_> = self
            .slots
            .iter()
            .filter(|(_, s)| {
                matches!(s.phase, Phase::Running(_) | Phase::Idle(_))
                    && s.manifest
                        .all_permissions()
                        .any(|p| p.to_string().contains(PROJECT_ROOTS))
            })
            .map(|(id, _)| id.clone())
            .collect();
        self.stop_many(&ids, REVOKE_GRACE);
        for id in ids {
            self.try_start(&id, now.max(Instant::now()));
        }
    }

    pub fn shutdown(&mut self) {
        let ids: Vec<_> = self.slots.keys().cloned().collect();
        self.stop_many(&ids, self.cfg.grace);
    }

    pub fn status(&self) -> Vec<PluginStatus> {
        self.slots
            .iter()
            .map(|(id, s)| {
                let (state, pid, registered) = match &s.phase {
                    Phase::Running(r) => (
                        "running".to_string(),
                        Some(r.child.id()),
                        r.registered.load(Ordering::SeqCst),
                    ),
                    Phase::Backoff(_) => ("restarting".to_string(), None, false),
                    Phase::Disabled(w) => (format!("disabled: {w}"), None, false),
                    Phase::Idle(w) => (format!("stopped: {w}"), None, false),
                };
                PluginStatus {
                    id: id.clone(),
                    state,
                    pid,
                    registered,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_schedule_then_disable_after_five_rapid_failures() {
        let mut r = Restart::default();
        let rapid = Duration::from_secs(1);
        let secs = |d: Decision| match d {
            Decision::RetryAfter(d) => d.as_secs(),
            Decision::Disable => 0,
        };
        assert_eq!(
            [
                r.on_exit(rapid),
                r.on_exit(rapid),
                r.on_exit(rapid),
                r.on_exit(rapid)
            ]
            .map(secs),
            [1, 2, 5, 10]
        );
        assert_eq!(r.on_exit(rapid), Decision::Disable);
    }

    #[test]
    fn a_long_run_resets_the_failure_streak() {
        let mut r = Restart::default();
        for _ in 0..4 {
            r.on_exit(Duration::from_secs(1));
        }
        assert_eq!(
            r.on_exit(Duration::from_secs(120)),
            Decision::RetryAfter(Duration::from_secs(1))
        );
    }
}
