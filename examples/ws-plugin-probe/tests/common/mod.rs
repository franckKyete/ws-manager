//! A real project and a host, shared by the end-to-end tests.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use ws_core::plugin::PluginRuntime;
use ws_plugin_api::{Manifest, Permission};
use ws_plugin_host::grants::GrantStore;
use ws_plugin_host::paths::PluginDirs;
use ws_plugin_host::runtime::HostRuntime;
use ws_plugin_host::supervisor::SupervisorConfig;

pub const PROBE: &str = env!("CARGO_BIN_EXE_ws-plugin-probe");

pub fn git(dir: &Path, args: &[&str]) {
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
pub fn project(root: &Path) {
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

pub fn workspace(root: &Path, name: &str) {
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

pub struct Env {
    pub _tmp: tempfile::TempDir,
    pub _short: tempfile::TempDir,
    pub root: PathBuf,
    pub home: PathBuf,
    pub dirs: PluginDirs,
    pub host: HostRuntime,
}

impl Env {
    pub fn new() -> Self {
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
        let mut config = SupervisorConfig::new(dirs.clone());
        config.ws = ws_binary();
        let host = HostRuntime::new(config, Arc::new(move || roots.clone()));
        Self {
            _tmp: tmp,
            _short: short,
            root,
            home,
            dirs,
            host,
        }
    }

    pub fn install(&self, id: &str, script: Value, permissions: &[&str]) {
        self.install_with(id, script, permissions, json!({}));
    }

    /// `extra` adds manifest fields, such as `commands` or `rpc_methods`.
    pub fn install_with(&self, id: &str, script: Value, permissions: &[&str], extra: Value) {
        let sha = hex::encode(Sha256::digest(fs::read(PROBE).unwrap()));
        let events: &[&str] = match permissions.contains(&"ws.events") {
            true => &["workspace.created", "workspace.ended"],
            false => &[],
        };
        let text = json!({
            "id": id, "name": id, "version": "0.1.0", "protocol": 1, "autostart": true,
            "entry": PROBE, "entry_sha256": sha,
            "events": events,
            "permissions": {"required": permissions}
        });
        let mut manifest = text;
        for (key, value) in extra.as_object().unwrap() {
            manifest[key] = value.clone();
        }
        let text = manifest.to_string();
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

    pub fn wait<T>(&mut self, what: &str, mut ready: impl FnMut(&Self) -> Option<T>) -> T {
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

    pub fn report(&mut self, id: &str) -> Value {
        self.wait("the probe's report", |env| {
            let file = env.dirs.plugin_data(id).join("report.json");
            serde_json::from_slice(&fs::read(file).ok()?).ok()
        })
    }
}

pub fn response<'a>(report: &'a Value, method: &str) -> &'a Value {
    let call = report["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == method)
        .unwrap_or_else(|| panic!("no call {method}"));
    &call["response"]
}

/// The `ws` executable, which is what mutations run; built next to the probe.
pub fn ws_binary() -> PathBuf {
    Path::new(PROBE).parent().unwrap().join("ws")
}
