//! Changing things: everything a plugin does through the core stays inside its sandbox,
//! except the network half of git, which must never consult anything it could write.

mod common;

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value};
use ws_core::plugin::PluginRuntime;
use ws_plugin_host::grants::GrantStore;
use ws_plugin_host::remotes::RemoteStore;

struct Remote(Child);

impl Drop for Remote {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `git daemon` serving `dir` on a free local port.
fn serve(dir: &Path) -> (Remote, u16) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let exec = Command::new("git").arg("--exec-path").output().unwrap();
    let daemon = Path::new(String::from_utf8(exec.stdout).unwrap().trim()).join("git-daemon");
    let child = Command::new(daemon)
        .args([
            "--export-all",
            "--enable=receive-pack",
            "--listen=127.0.0.1",
        ])
        .arg(format!("--port={port}"))
        .arg(format!("--base-path={}", dir.display()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let remote = Remote(child);
    let started = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(started.elapsed() < Duration::from_secs(10), "no git daemon");
        std::thread::sleep(Duration::from_millis(20));
    }
    (remote, port)
}

fn rev(dir: &Path, what: &str) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", what])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn hook(repo: &Path, name: &str, script: &str) {
    let file = repo.join("hooks").join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Is a process with exactly these arguments alive?
fn running(args: &str) -> bool {
    let wanted: Vec<u8> = args
        .split(' ')
        .flat_map(|a| [a.as_bytes(), &[0]].concat())
        .collect();
    fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .any(|e| fs::read(e.path().join("cmdline")).is_ok_and(|c| c == wanted))
}

#[test]
fn mutations_run_inside_the_sandbox_and_processes_die_with_their_grant() {
    let built = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "-p", "ws-cli"])
        .status()
        .unwrap();
    assert!(built.success() && ws_binary().is_file(), "cannot build ws");

    let mut env = Env::new();
    let marker = env.home.join("hook-ran");
    let bashrc = env.home.join(".bashrc").display().to_string();
    let bare = env.root.join(".bare/app.git");

    // A remote whose `pullme` branch is one commit ahead of the workspace's.
    workspace(&env.root, "pullme");
    workspace(&env.root, "gone");
    let remotes = env.root.parent().unwrap().join("remotes");
    fs::create_dir_all(&remotes).unwrap();
    git(
        &remotes,
        &["clone", "-q", "--bare", bare.to_str().unwrap(), "app.git"],
    );
    let other = env.root.parent().unwrap().join("other");
    git(
        &remotes,
        &[
            "clone",
            "-q",
            "-b",
            "pullme",
            "app.git",
            other.to_str().unwrap(),
        ],
    );
    fs::write(other.join("NEWS"), "from the remote").unwrap();
    git(&other, &["add", "."]);
    git(&other, &["commit", "-qm", "news"]);
    git(&other, &["push", "-q", "origin", "pullme"]);
    // Something to push.
    let feat = env.root.join("workspaces/feat/app");
    fs::write(feat.join("WORK"), "local").unwrap();
    git(&feat, &["add", "."]);
    git(&feat, &["commit", "-qm", "work"]);
    let (_remote, port) = serve(&remotes);
    let url = format!("git://127.0.0.1:{port}/app.git");
    for plugin in ["writer", "reader", "thief"] {
        RemoteStore::new(&env.dirs)
            .approve(plugin, &env.root, "app", &url)
            .unwrap();
    }
    // The repository's own idea of its remote is not believed: a plugin can write it.
    git(&remotes, &["init", "-q", "--bare", "elsewhere.git"]);
    let elsewhere = format!("git://127.0.0.1:{port}/elsewhere.git");
    git(&bare, &["config", "remote.origin.url", &elsewhere]);
    // Hooks a plugin could plant must run nowhere.
    for name in ["pre-push", "post-merge", "post-checkout"] {
        hook(&bare, name, &format!("touch {}", marker.display()));
    }

    let sleep = format!("/usr/bin/sleep 6{}", std::process::id());
    let repo = |ws: &str| json!({"workspace": ws, "repo": "app"});
    let calls = json!([
        {"method": "workspace.create", "params": {"workspace": "made", "repos": ["app"], "base": "main"}},
        {"method": "workspace.exec", "params": {"workspace": "made",
            "command": [format!("echo inside > made-by-exec; echo escaped >> {bashrc}; true")]}},
        {"method": "repo.lock", "params": repo("made")},
        {"method": "repo.unlock", "params": repo("made")},
        {"method": "env.sync", "params": {"workspace": "made"}},
        {"method": "git.push", "params": repo("feat")},
        {"method": "git.pull", "params": repo("pullme")},
        {"method": "project.register", "params": {}},
        {"method": "process.start", "params": {"workspace": "feat", "service": "nap",
            "command": sleep.split(' ').collect::<Vec<_>>()}},
        {"method": "process.list", "params": {"workspace": "feat"}},
        {"method": "workspace.end", "params": {"workspace": "gone", "force": true}},
    ]);
    let net = format!("net:port:{port}");
    env.install(
        "writer",
        json!({"calls": calls}),
        &[
            "ws.workspaces.read",
            "ws.workspaces.write",
            "ws.git.write",
            "ws.exec.run",
            "ws.process.read",
            "ws.process.control",
            "fs.write:${PROJECT_ROOTS}",
            &net,
        ],
    );
    // Same API permissions, but it cannot write the project and has no network.
    env.install(
        "reader",
        json!({"calls": [
            {"method": "workspace.create", "params": {"workspace": "sneaky", "repos": ["app"]}},
            {"method": "git.push", "params": repo("feat")},
            {"method": "git.pull", "params": repo("feat")},
        ]}),
        &[
            "ws.workspaces.read",
            "ws.workspaces.write",
            "ws.git.write",
            "fs.read:${PROJECT_ROOTS}",
        ],
    );
    env.host.start();

    let report = env.report("reader");
    for method in ["workspace.create", "git.push", "git.pull"] {
        let error = &response(&report, method)["error"];
        assert_eq!(error["code"], "capability_denied", "{method}: {error}");
    }
    assert!(!env.root.join("workspaces/sneaky").exists());

    let report = env.report("writer");
    let result = |method: &str| {
        let r = response(&report, method);
        assert!(r.get("error").is_none(), "{method}: {r}");
        r["result"].clone()
    };
    let succeeded = |method: &str| {
        let r: Value = result(method);
        assert_eq!(r["exit_code"], 0, "{method}: {r}");
    };
    succeeded("workspace.create");
    assert!(env.root.join("workspaces/made/workspace.yml").is_file());
    succeeded("workspace.exec");
    assert!(env.root.join("workspaces/made/app/made-by-exec").is_file());
    assert_eq!(fs::read_to_string(&bashrc).unwrap(), "# mine");
    succeeded("repo.lock");
    succeeded("repo.unlock");
    succeeded("env.sync");
    result("git.push");
    assert_eq!(rev(&remotes.join("app.git"), "feat"), rev(&feat, "HEAD"));
    result("git.pull");
    assert_eq!(
        rev(&env.root.join("workspaces/pullme/app"), "HEAD"),
        rev(&other, "HEAD")
    );
    succeeded("workspace.end");
    assert!(!env.root.join("workspaces/gone/app").exists());
    assert!(!marker.exists(), "a repository hook ran");
    assert_eq!(
        response(&report, "project.register")["error"]["code"],
        "unavailable"
    );

    let honest = result("git.pull");
    assert!(honest["head"].is_string());

    let has = |repo: &str, oid: &str| {
        Command::new("git")
            .arg("-C")
            .arg(remotes.join(repo))
            .args(["cat-file", "-e", oid])
            .status()
            .unwrap()
            .success()
    };
    assert!(!has("elsewhere.git", &rev(&feat, "HEAD")));
    // Nor can it push what only an `alternates` file lets the repository see.
    let outside = env.root.parent().unwrap().join("outside");
    fs::create_dir_all(&outside).unwrap();
    git(&outside, &["init", "-q"]);
    fs::write(outside.join("secret"), "private").unwrap();
    git(&outside, &["add", "."]);
    git(&outside, &["commit", "-qm", "secret"]);
    let secret = rev(&outside, "HEAD");
    workspace(&env.root, "thief");
    fs::write(
        bare.join("objects/info/alternates"),
        format!("{}\n", outside.join(".git/objects").display()),
    )
    .unwrap();
    git(
        &env.root.join("workspaces/thief/app"),
        &["reset", "-q", "--soft", &secret],
    );
    env.install(
        "thief",
        json!({"calls": [{"method": "git.push", "params": repo("thief")}]}),
        &[
            "ws.workspaces.read",
            "ws.git.write",
            "fs.write:${PROJECT_ROOTS}",
            &net,
        ],
    );
    let stolen = env.report("thief");
    assert!(
        response(&stolen, "git.push").get("error").is_some(),
        "{stolen}"
    );
    // Refused because the sandboxed git cannot see the object, not for lack of a grant.
    assert_eq!(
        response(&stolen, "git.push")["error"]["code"],
        "internal",
        "{stolen}"
    );
    assert!(!has("app.git", &secret), "an outside object was pushed");

    result("process.start");
    let listed = result("process.list");
    assert_eq!(listed[0]["owner"], "writer", "{listed}");
    assert!(running(&sleep));
    GrantStore::new(env.dirs.grants_file())
        .revoke_all("writer")
        .unwrap();
    env.wait("the plugin-started process to die", |_| {
        (!running(&sleep)).then_some(())
    });
    env.host.shutdown();
}
