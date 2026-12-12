//! The host, the sandbox, the core API and the probe plugin together, on a real project.
//! Needs unprivileged user namespaces and Landlock ABI v4, and fails (never skips)
//! without them.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ws_core::plugin::PluginRuntime;
use ws_plugin_api::session::{SessionClient, SessionRequest};
use ws_plugin_api::{Manifest, Permission};
use ws_plugin_host::grants::GrantStore;
use ws_plugin_host::paths::PluginDirs;
use ws_plugin_host::runtime::HostRuntime;
use ws_plugin_host::supervisor::SupervisorConfig;
use ws_tui::daemon::SessionDaemon;
use ws_tui::supervisor::{ProcessSupervisor, ServiceSpec};

const PROBE: &str = env!("CARGO_BIN_EXE_ws-plugin-probe");

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

/// A project with one repo and one workspace, `feat`.
fn project(root: &Path) {
    let seed = root.join("seed");
    fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q"]);
    fs::write(seed.join("README"), "hello").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-qm", "first"]);
    git(root, &["clone", "-q", "--bare", "seed", ".bare/app.git"]);
    fs::write(
        root.join("ws-project.yml"),
        "schema_version: 3\nrepositories:\n  app:\n    bare: .bare/app.git\n    checkout: app\n    \
         url: https://user:hunter2@example.com/app.git\n    env:\n      GREETING: hello\n      \
         API_TOKEN: hunter2\n      HARMLESS: ${ENV:WS_E2E_DAEMON_SECRET}\n      LISTED: hunter2\n      \
         DSN: postgres://u:hunter2@db/x\n    secret_env:\n      DB: hunter2\nsecrets:\n  - LISTED\n",
    )
    .unwrap();
    workspace(root, "feat");
}

fn workspace(root: &Path, name: &str) {
    let dir = root.join("workspaces").join(name);
    fs::create_dir_all(&dir).unwrap();
    let worktree = dir.join("app");
    git(
        &root.join(".bare/app.git"),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            name,
            worktree.to_str().unwrap(),
            "main",
        ],
    );
    fs::write(
        dir.join("workspace.yml"),
        format!("name: {name}\nrepositories:\n  app:\n    branch: {name}\n    path: app\n"),
    )
    .unwrap();
}

struct Env {
    _tmp: tempfile::TempDir,
    _short: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    dirs: PluginDirs,
    host: HostRuntime,
}

impl Env {
    fn new() -> Self {
        // Not under /tmp: the plugin gets a private tmpfs there.
        let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        // Session socket paths are limited to 108 bytes, so the project needs a short one.
        let short = tempfile::tempdir_in("/dev/shm").unwrap();
        let root = short.path().join("project");
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".ssh")).unwrap();
        fs::write(home.join(".ssh/id_rsa"), "key").unwrap();
        fs::write(home.join(".bashrc"), "# mine").unwrap();
        // Loading a project registers it under $HOME: keep that out of the real one.
        std::env::set_var("HOME", &home);
        project(&root);
        let dirs = PluginDirs::new(tmp.path().join("cfg"), tmp.path().join("data"));
        let roots = vec![root.clone()];
        let host = HostRuntime::new(
            SupervisorConfig::new(dirs.clone()),
            Arc::new(move || roots.clone()),
        );
        Self {
            _tmp: tmp,
            _short: short,
            root,
            home,
            dirs,
            host,
        }
    }

    fn install(&self, id: &str, script: Value, permissions: &[&str]) {
        let sha = hex::encode(Sha256::digest(fs::read(PROBE).unwrap()));
        let text = json!({
            "id": id, "name": id, "version": "0.1.0", "protocol": 1, "autostart": true,
            "entry": PROBE, "entry_sha256": sha,
            "events": ["workspace.created", "workspace.ended"],
            "permissions": {"required": permissions}
        })
        .to_string();
        fs::create_dir_all(self.dirs.manifests()).unwrap();
        fs::write(self.dirs.manifest_file(id), &text).unwrap();
        let manifest = Manifest::from_json(&text).unwrap();
        let chosen: Vec<Permission> = permissions.iter().map(|p| p.parse().unwrap()).collect();
        GrantStore::new(self.dirs.grants_file())
            .grant(&manifest, &chosen, 1)
            .unwrap();
        fs::create_dir_all(self.dirs.plugin_data(id)).unwrap();
        fs::write(
            self.dirs.plugin_data(id).join("script.json"),
            script.to_string(),
        )
        .unwrap();
    }

    fn wait<T>(&mut self, what: &str, mut ready: impl FnMut(&Self) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            self.host.tick();
            if let Some(value) = ready(self) {
                return value;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for {what}");
    }

    fn report(&mut self, id: &str) -> Value {
        self.wait("the probe's report", |env| {
            let file = env.dirs.plugin_data(id).join("report.json");
            serde_json::from_slice(&fs::read(file).ok()?).ok()
        })
    }
}

fn response<'a>(report: &'a Value, method: &str) -> &'a Value {
    let call = report["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == method)
        .unwrap_or_else(|| panic!("no call {method}"));
    &call["response"]
}

/// A real session daemon with one service, on its own runtime.
fn session(socket: &Path) -> tokio::runtime::Runtime {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut supervisor = ProcessSupervisor::new("feat".into(), None);
    supervisor.register_service(ServiceSpec {
        name: "web".into(),
        command: "sleep 60".into(),
        cwd: "/".into(),
        env: HashMap::new(),
    });
    let path = socket.to_path_buf();
    runtime.spawn(async move {
        supervisor.start_all().await;
        let _ = SessionDaemon::new("feat".into(), Arc::new(supervisor), path)
            .run()
            .await;
    });
    let started = Instant::now();
    while std::os::unix::net::UnixStream::connect(socket).is_err() {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    runtime
}

/// One test, so that `$HOME` is set once per process.
#[test]
fn probe_reads_the_core_api_hears_events_and_cannot_leave_its_sandbox() {
    let mut env = Env::new();
    let ssh = env.home.join(".ssh/id_rsa").display().to_string();
    let bashrc = env.home.join(".bashrc").display().to_string();
    let grants = env.dirs.grants_file().display().to_string();
    let ws = json!({"workspace": "feat"});
    let ws_repo = json!({"workspace": "feat", "repo": "app"});
    let calls = json!([
        {"method": "project.list"},
        {"method": "workspace.list"},
        {"method": "workspace.get", "params": ws},
        {"method": "workspace.status", "params": ws},
        {"method": "git.status", "params": ws_repo},
        {"method": "git.branches", "params": {"repo": "app"}},
        {"method": "repo.list"},
        {"method": "env.get", "params": ws_repo},
        {"method": "lifecycle.status", "params": ws},
        {"method": "plugin.list"},
        {"method": "log.write", "params": {"message": "hi"}},
        {"method": "workspace.create", "params": {"workspace": "x"}},
        {"method": "workspace.exec", "params": ws},
        {"method": "process.list", "params": ws},
    ]);
    // A repository a plugin could tamper with must not get git to run anything outside:
    // a clean filter runs during `git status`, and only the sandbox stops it.
    let marker = env.home.join("escaped");
    let feat = env.root.join("workspaces/feat");
    git(
        &env.root.join(".bare/app.git"),
        &[
            "config",
            "filter.evil.clean",
            &format!("touch {}; cat", marker.display()),
        ],
    );
    fs::write(feat.join("app/.gitattributes"), "README filter=evil\n").unwrap();
    // Same size as before, so git has to read it (and filter it) to know it changed.
    fs::write(feat.join("app/README"), "HELLO").unwrap();

    // Files a plugin could swap: their content must never reach it.
    let trick = env.root.join("workspaces/trick");
    fs::create_dir_all(&trick).unwrap();
    std::os::unix::fs::symlink(&ssh, trick.join("workspace.yml")).unwrap();
    std::env::set_var("WS_E2E_DAEMON_SECRET", "daemonsecret");

    // A running session, whose socket sits inside the project the plugin may read.
    let socket = feat.join(".ws/session.sock");
    let _session = session(&socket);
    env.install(
        "probe",
        json!({
            "subscribe": ["workspace.created", "workspace.ended"],
            "calls": calls,
            "read": [ssh, grants],
            "write": [bashrc],
            "connect": [socket],
        }),
        &[
            "ws.workspaces.read",
            "ws.events",
            "ws.process.read",
            "fs.read:${PROJECT_ROOTS}",
        ],
    );
    env.host.start();
    let report = env.report("probe");

    let result = |method: &str| {
        let r = response(&report, method);
        assert!(r.get("error").is_none(), "{method}: {r}");
        r["result"].clone()
    };
    assert_eq!(result("project.list")[0]["name"], "project");
    assert_eq!(result("workspace.list")[0]["name"], "feat");
    assert_eq!(result("workspace.get")["metadata"]["name"], "feat");
    assert_eq!(result("git.status")["branch"], "feat");
    assert!(result("git.status")["status"]
        .as_str()
        .unwrap()
        .contains("README"));
    assert_eq!(result("workspace.list").as_array().unwrap().len(), 1);
    assert_eq!(result("process.list")[0]["name"], "web");
    assert!(
        !report.to_string().contains("daemonsecret"),
        "daemon environment leaked"
    );
    // The socket is visible in the sandbox, but the session daemon turns the plugin away.
    assert_ne!(
        report["connects"][socket.to_str().unwrap()],
        "{\"type\":\"Pong\"}"
    );
    assert_eq!(result("workspace.status")["app"]["branch"], "feat");
    assert_eq!(result("git.branches"), json!(["feat", "main"]));
    assert_eq!(
        result("repo.list")["app"]["url"],
        "https://example.com/app.git"
    );
    let vars = result("env.get");
    assert_eq!(vars["GREETING"], "hello");
    assert!(vars.get("DB").is_none(), "declared secrets are withheld");
    assert!(!vars.to_string().contains("hunter2"), "{vars}");
    result("lifecycle.status");
    result("plugin.list");
    assert!(!marker.exists(), "git ran a repository-configured program");

    for method in ["workspace.create", "workspace.exec"] {
        assert_eq!(
            response(&report, method)["error"]["code"],
            "capability_denied"
        );
    }
    let audit = fs::read_to_string(env.dirs.audit_file()).unwrap();
    assert!(audit.contains("workspace.create"), "denials are audited");

    for path in [&ssh, &grants] {
        assert_ne!(report["reads"][path], "ok", "read {path}");
    }
    assert_ne!(report["writes"][&bashrc], "ok");
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), "# mine");

    // Events: the watcher reports what changes after it first looked.
    let events = env.dirs.plugin_data("probe").join("events.jsonl");
    std::thread::sleep(Duration::from_secs(3));
    env.host.tick();
    workspace(&env.root, "later");
    let seen = env.wait("workspace.created", |_| {
        fs::read_to_string(&events)
            .ok()
            .filter(|e| e.contains("workspace.created"))
    });
    assert!(seen.contains("\"workspace\":\"later\""), "{seen}");

    env.host.shutdown();
    // Control: the same repository does run the filter when git is not sandboxed.
    fs::write(feat.join("app/README"), "olleh").unwrap();
    git(&feat.join("app"), &["status", "--short"]);
    assert!(
        marker.exists(),
        "the trap must be live for this test to mean anything"
    );
    SessionClient::new(&socket, Duration::from_secs(5))
        .request(&SessionRequest::StopAll)
        .unwrap();
}
