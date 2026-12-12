//! The host, the sandbox, the core API and the probe plugin together, on a real project.
//! Needs unprivileged user namespaces and Landlock ABI v4, and fails (never skips)
//! without them.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use ws_core::plugin::PluginRuntime;
use ws_plugin_api::session::{SessionClient, SessionRequest};
use ws_tui::daemon::SessionDaemon;
use ws_tui::supervisor::{ProcessSupervisor, ServiceSpec};

mod common;
use common::*;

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
