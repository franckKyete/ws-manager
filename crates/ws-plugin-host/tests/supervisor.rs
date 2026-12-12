//! End-to-end supervision tests: real sandboxed child processes (bash scripts speaking the
//! protocol on fd 3). These need unprivileged user namespaces and Landlock ABI v4, and
//! fail (never skip) when the host cannot provide them.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use sha2::{Digest, Sha256};
use ws_plugin_api::{Manifest, Permission, Request, Response};
use ws_plugin_host::conn::RequestHandler;
use ws_plugin_host::grants::GrantStore;
use ws_plugin_host::paths::PluginDirs;
use ws_plugin_host::supervisor::{Supervisor, SupervisorConfig};

const GOOD: &str = r#"
printf '{"id":1,"method":"register","params":{"id":"%s","protocol":1}}\n' "$WS_PLUGIN_NAME" >&3
read -r reply <&3
printf '%s\n' "$reply" > "$WS_PLUGIN_DATA_DIR/reply.json"
while read -r line <&3; do
  case "$line" in *shutdown*) echo bye > "$WS_PLUGIN_DATA_DIR/bye"; exit 0;; esac
done
"#;

struct Env {
    _tmp: tempfile::TempDir,
    dirs: PluginDirs,
    logs: Arc<Mutex<Vec<String>>>,
}

impl Env {
    fn new() -> Self {
        // Not under /tmp: plugins get a private tmpfs there.
        let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let dirs = PluginDirs::new(tmp.path().join("cfg"), tmp.path().join("data"));
        Self {
            _tmp: tmp,
            dirs,
            logs: Arc::default(),
        }
    }

    fn config(&self) -> SupervisorConfig {
        let mut cfg = SupervisorConfig::new(self.dirs.clone());
        let logs = Arc::clone(&self.logs);
        cfg.log = Arc::new(move |m| logs.lock().unwrap().push(m));
        cfg.grace = Duration::from_secs(3);
        cfg
    }

    fn install(&self, id: &str, script: &str, perms: serde_json::Value) -> Manifest {
        let dir = self.dirs.config.parent().unwrap().join("bin").join(id);
        fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("plugin.sh");
        fs::write(&entry, format!("#!/bin/bash\n{script}")).unwrap();
        fs::set_permissions(&entry, fs::Permissions::from_mode(0o755)).unwrap();
        let sha = hex::encode(Sha256::digest(fs::read(&entry).unwrap()));
        let text = json!({
            "id": id, "name": id, "version": "1", "protocol": 1, "autostart": true,
            "entry": entry, "entry_sha256": sha, "permissions": perms
        })
        .to_string();
        fs::create_dir_all(self.dirs.manifests()).unwrap();
        fs::write(self.dirs.manifest_file(id), &text).unwrap();
        Manifest::from_json(&text).unwrap()
    }

    fn grant(&self, m: &Manifest, perms: &[&str]) {
        let chosen: Vec<Permission> = perms.iter().map(|p| p.parse().unwrap()).collect();
        GrantStore::new(self.dirs.grants_file())
            .grant(m, &chosen, 1)
            .unwrap();
    }

    fn data(&self, id: &str, file: &str) -> PathBuf {
        self.dirs.plugin_data(id).join(file)
    }
}

fn wait(sup: &mut Supervisor, what: &str, mut done: impl FnMut(&Supervisor) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        sup.tick(Instant::now());
        if done(sup) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}; status: {:?}", sup.status());
}

fn registered(id: &'static str) -> impl FnMut(&Supervisor) -> bool {
    move |s| s.status().iter().any(|p| p.id == id && p.registered)
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

const READ: &[&str] = &["ws.workspaces.read"];

fn perms() -> serde_json::Value {
    json!({"required": ["ws.workspaces.read"], "optional": ["ws.process.read"]})
}

#[test]
fn granted_plugin_registers_gets_its_grants_and_shuts_down_gracefully() {
    let env = Env::new();
    let m = env.install("probe", GOOD, perms());
    env.grant(&m, &["ws.workspaces.read", "ws.process.read"]);
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    wait(&mut sup, "registration", registered("probe"));
    wait(&mut sup, "reply file", |_| {
        env.data("probe", "reply.json").exists()
    });
    let reply: serde_json::Value =
        serde_json::from_str(&read(&env.data("probe", "reply.json"))).unwrap();
    assert_eq!(
        reply["result"]["granted"],
        json!(["ws.workspaces.read", "ws.process.read"])
    );
    assert_eq!(reply["result"]["protocol"], 1);
    sup.shutdown();
    assert!(
        env.data("probe", "bye").exists(),
        "plugin saw the shutdown notification"
    );
    assert!(sup.status()[0].state.starts_with("stopped"));
}

#[test]
fn unconsented_and_tampered_plugins_never_start() {
    let env = Env::new();
    let _unconsented = env.install("nogrant", GOOD, perms());
    let tampered = env.install("tampered", GOOD, perms());
    env.grant(&tampered, READ);
    let entry = PathBuf::from(&tampered.entry);
    fs::write(
        &entry,
        "#!/bin/bash\necho evil > \"$WS_PLUGIN_DATA_DIR/pwned\"\n",
    )
    .unwrap();
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    std::thread::sleep(Duration::from_millis(300));
    let status = sup.status();
    assert!(status.iter().all(|s| s.pid.is_none()), "{status:?}");
    assert!(status
        .iter()
        .find(|s| s.id == "nogrant")
        .unwrap()
        .state
        .contains("needs consent"));
    assert!(status
        .iter()
        .find(|s| s.id == "tampered")
        .unwrap()
        .state
        .contains("entry_sha256"));
    assert!(!env.data("tampered", "pwned").exists());
}

#[test]
fn incompatible_protocol_is_rejected_cleanly() {
    let env = Env::new();
    let script = r#"
printf '{"id":1,"method":"register","params":{"id":"%s","protocol":99}}\n' "$WS_PLUGIN_NAME" >&3
read -r reply <&3
printf '%s\n' "$reply" > "$WS_PLUGIN_DATA_DIR/reply.json"
"#;
    let m = env.install("old", script, perms());
    env.grant(&m, READ);
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    wait(&mut sup, "reply", |_| {
        env.data("old", "reply.json").exists()
    });
    assert!(read(&env.data("old", "reply.json")).contains("version_mismatch"));
}

#[test]
fn crash_loops_back_off_then_disable_after_five_rapid_failures() {
    let env = Env::new();
    let m = env.install("crashy", "exit 1\n", perms());
    env.grant(&m, READ);
    let mut sup = Supervisor::new(env.config());
    let t0 = Instant::now();
    sup.start_all(t0);
    std::thread::sleep(Duration::from_millis(300));
    sup.tick(t0);
    sup.tick(t0 + Duration::from_millis(900));
    assert_eq!(
        sup.status()[0].state,
        "restarting",
        "backoff is at least 1 s"
    );
    for i in 1..=40u64 {
        std::thread::sleep(Duration::from_millis(100));
        // Fake clock: 11 s steps outlast each backoff, yet every run still counts as rapid.
        sup.tick(t0 + Duration::from_secs(11 * i));
        if sup.status()[0].state.starts_with("disabled") {
            return;
        }
    }
    panic!("never disabled: {:?}", sup.status());
}

#[test]
fn silent_plugin_is_killed_after_the_connect_timeout() {
    let env = Env::new();
    let m = env.install("mute", "sleep 30\n", perms());
    env.grant(&m, READ);
    let mut cfg = env.config();
    cfg.connect_timeout = Duration::from_secs(1);
    let mut sup = Supervisor::new(cfg);
    let t0 = Instant::now();
    sup.start_all(t0);
    std::thread::sleep(Duration::from_millis(300));
    sup.tick(t0 + Duration::from_secs(2));
    assert_eq!(sup.status()[0].state, "restarting");
    assert!(env
        .logs
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("did not register")));
}

#[test]
fn revoking_an_optional_permission_restarts_narrower_and_a_required_one_disables() {
    let env = Env::new();
    let m = env.install("probe", GOOD, perms());
    env.grant(&m, &["ws.workspaces.read", "ws.process.read"]);
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    wait(&mut sup, "first registration", registered("probe"));
    wait(&mut sup, "first reply", |_| {
        read(&env.data("probe", "reply.json")).contains("ws.process.read")
    });

    let store = GrantStore::new(env.dirs.grants_file());
    store
        .revoke("probe", &["ws.process.read".parse().unwrap()])
        .unwrap();
    sup.refresh(Instant::now());
    wait(&mut sup, "narrower registration", registered("probe"));
    wait(&mut sup, "narrower reply", |_| {
        let r = read(&env.data("probe", "reply.json"));
        r.contains("ws.workspaces.read") && !r.contains("ws.process.read")
    });

    store
        .revoke("probe", &["ws.workspaces.read".parse().unwrap()])
        .unwrap();
    sup.refresh(Instant::now());
    let s = &sup.status()[0];
    assert!(s.pid.is_none() && s.state.contains("revoked"), "{s:?}");
}

#[test]
fn a_plugin_installed_while_running_starts_on_refresh_and_stops_when_removed() {
    let env = Env::new();
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    assert!(sup.status().is_empty());
    let m = env.install("late", GOOD, perms());
    env.grant(&m, READ);
    sup.refresh(Instant::now());
    wait(&mut sup, "registration", registered("late"));
    fs::remove_file(env.dirs.manifest_file("late")).unwrap();
    sup.refresh(Instant::now());
    assert!(sup.status().is_empty());
}

#[test]
fn a_plugin_that_hangs_up_but_keeps_running_is_restarted() {
    let env = Env::new();
    let script = r#"
printf '{"id":1,"method":"register","params":{"id":"%s","protocol":1}}\n' "$WS_PLUGIN_NAME" >&3
read -r reply <&3
exec 3>&-
sleep 30
"#;
    let m = env.install("hangup", script, perms());
    env.grant(&m, READ);
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    wait(&mut sup, "restart after hang-up", |_| {
        env.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("closed its connection"))
    });
}

/// Writes a heartbeat until it is really dead, records SIGTERM, ignores everything else.
const STUBBORN: &str = r#"
printf '{"id":1,"method":"register","params":{"id":"%s","protocol":1}}\n' "$WS_PLUGIN_NAME" >&3
read -r reply <&3
trap 'echo term > "$WS_PLUGIN_DATA_DIR/term"' TERM
while true; do echo x >> "$WS_PLUGIN_DATA_DIR/beat"; sleep 0.05; done
"#;

fn assert_dead(env: &Env, id: &str) {
    let beat = env.data(id, "beat");
    let before = fs::metadata(&beat).unwrap().len();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fs::metadata(&beat).unwrap().len(),
        before,
        "{id} is still running"
    );
}

#[test]
fn a_stubborn_plugin_gets_sigterm_after_the_grace_period_then_sigkill() {
    let env = Env::new();
    for id in ["stubborn", "mule"] {
        let m = env.install(id, STUBBORN, perms());
        env.grant(&m, READ);
    }
    let mut cfg = env.config();
    cfg.grace = Duration::from_secs(1);
    let mut sup = Supervisor::new(cfg);
    sup.start_all(Instant::now());
    wait(&mut sup, "registration", |s| {
        s.status().iter().all(|p| p.registered)
    });
    wait(&mut sup, "heartbeats", |_| {
        env.data("stubborn", "beat").exists() && env.data("mule", "beat").exists()
    });
    let began = Instant::now();
    sup.shutdown();
    let took = began.elapsed();
    // One shared deadline, not one per plugin.
    assert!(
        took >= Duration::from_secs(1) && took < Duration::from_millis(2500),
        "{took:?}"
    );
    for id in ["stubborn", "mule"] {
        assert!(env.data(id, "term").exists(), "SIGTERM reached {id}");
        assert_dead(&env, id);
    }
}

#[test]
fn revoke_kills_an_uncooperative_plugin() {
    let env = Env::new();
    let m = env.install("stubborn", STUBBORN, perms());
    env.grant(&m, READ);
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    wait(&mut sup, "heartbeat", |_| {
        env.data("stubborn", "beat").exists()
    });
    GrantStore::new(env.dirs.grants_file())
        .revoke_all("stubborn")
        .unwrap();
    sup.refresh(Instant::now());
    assert!(sup.status()[0].pid.is_none());
    assert_dead(&env, "stubborn");
}

#[test]
fn what_runs_is_the_verified_copy_and_a_fifo_entry_cannot_hang_the_host() {
    let env = Env::new();
    let script = r#"echo "$0" > "$WS_PLUGIN_DATA_DIR/self"; sleep 30"#;
    let m = env.install("copy", script, perms());
    env.grant(&m, READ);
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    wait(&mut sup, "self path", |_| {
        read(&env.data("copy", "self")).contains("plugin-bin/copy/")
    });
    sup.shutdown();

    fs::remove_file(&m.entry).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(&m.entry)
        .status()
        .unwrap()
        .success());
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    assert!(sup.status()[0].state.contains("not a regular file"));
}

#[test]
fn plugins_come_back_once_a_corrupt_grant_store_is_repaired() {
    let env = Env::new();
    let m = env.install("probe", GOOD, perms());
    env.grant(&m, READ);
    let mut sup = Supervisor::new(env.config());
    sup.start_all(Instant::now());
    wait(&mut sup, "registration", registered("probe"));
    let good = fs::read(env.dirs.grants_file()).unwrap();
    fs::write(env.dirs.grants_file(), "{ not json").unwrap();
    sup.refresh(Instant::now());
    assert!(sup.status()[0].state.contains("grant store"));
    fs::write(env.dirs.grants_file(), good).unwrap();
    sup.refresh(Instant::now());
    wait(&mut sup, "registration again", registered("probe"));
}

struct Huge;

impl RequestHandler for Huge {
    fn handle(&self, _: &str, _: &[Permission], req: &Request) -> Response {
        Response::ok(req.id, json!("x".repeat(1024 * 1024)))
    }
}

#[test]
fn a_plugin_that_does_not_read_its_replies_is_restarted() {
    let env = Env::new();
    let script = r#"
printf '{"id":1,"method":"register","params":{"id":"%s","protocol":1}}\n' "$WS_PLUGIN_NAME" >&3
read -r reply <&3
for i in $(seq 2 40); do printf '{"id":%d,"method":"workspace.list"}\n' "$i" >&3; done
sleep 30
"#;
    let m = env.install("slow", script, perms());
    env.grant(&m, READ);
    let mut cfg = env.config();
    cfg.handler = Arc::new(Huge);
    let mut sup = Supervisor::new(cfg);
    sup.start_all(Instant::now());
    wait(&mut sup, "overflow", |_| {
        env.logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("outbound queue overflow"))
    });
}
