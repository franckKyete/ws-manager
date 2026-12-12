//! `ws plugin ...`: consent, the listing commands, and removal that leaves no trace.
//!
//! The epic's ten acceptance cases, and where each is covered:
//!   1 consent shows risk levels ............ here
//!   2 denial is structured and audited ..... e2e.rs
//!   3 kernel blocks ssh, bashrc, grants .... e2e.rs
//!   4, 5 revoking restarts or disables ..... ws-plugin-host/tests/supervisor.rs
//!   6 changed hash and permissions ......... ws-plugin-host grants tests
//!   7 no sandbox, no start ................. here (a grant it cannot honour) and
//!     ws-plugin-host sandbox tests (kernel support)
//!   8 plugin.call .......................... commands.rs
//!   9 command passes stdio ................. commands.rs
//!  10 started service dies on revoke ....... mutations.rs

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use ws_core::plugin::PluginRuntime;
use ws_plugin_host::consent::TextPrompter;
use ws_plugin_host::grants::GrantStore;
use ws_plugin_host::launch::LaunchContext;
use ws_plugin_host::manage::Manager;
use ws_plugin_host::paths::PluginDirs;
use ws_plugin_host::remotes::RemoteStore;

/// Run from the test project: run from below the real one, `ws` would find and load that.
fn ws(home: &Path, project: &Path, args: &[&str]) -> Output {
    Command::new(ws_binary())
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .current_dir(project)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn ok(home: &Path, project: &Path, args: &[&str]) -> String {
    let out = ws(home, project, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

fn prompter(answers: &str) -> TextPrompter<&[u8], Vec<u8>> {
    TextPrompter {
        input: answers.as_bytes(),
        out: Vec::new(),
    }
}

#[test]
fn plugins_are_installed_with_consent_managed_and_removed_without_a_trace() {
    let built = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "-p", "ws-cli"])
        .status()
        .unwrap();
    assert!(built.success() && ws_binary().is_file(), "cannot build ws");

    let mut env = Env::new();
    let home = env.home.clone();
    let root = env.root.clone();
    let dirs = PluginDirs::new(home.join("config/ws"), home.join("data/ws"));
    env.dirs = dirs.clone();
    let help = ok(&home, &root, &["--help"]);
    let zsh = ok(&home, &root, &["completion", "zsh"]);
    assert!(!help.contains("plugin"), "{help}");
    let url = "git@example.com:team/app.git";
    git(
        &env.root.join(".bare/app.git"),
        &["config", "remote.origin.url", url],
    );

    let manifest = json!({
        "id": "probe", "name": "Probe", "version": "0.1.0", "protocol": 1,
        "entry": PROBE,
        "entry_sha256": hex::encode(Sha256::digest(fs::read(PROBE).unwrap())),
        "commands": [{"name": "probe-cli", "about": "Exercise the probe plugin"}],
        "permissions": {
            "required": ["ws.workspaces.read", "ws.git.write"],
            "optional": ["fs.write:${PROJECT_ROOTS}"]
        }
    });
    let file = home.join("probe.json");
    fs::write(&file, manifest.to_string()).unwrap();
    let manager = Manager {
        ctx: LaunchContext {
            dirs: dirs.clone(),
            project_roots: vec![env.root.clone()],
            runtime_dir: None,
        },
        reserved: vec!["plugin".to_string(), "list".to_string()],
    };

    // No terminal, no consent: nothing is installed.
    let out = ws(&home, &root, &["plugin", "install", file.to_str().unwrap()]);
    assert!(!out.status.success(), "{out:?}");
    assert!(!dirs.manifest_file("probe").exists());
    // Declining installs nothing either.
    let mut no = prompter("n\n");
    assert!(manager.install(&file, Some(&mut no)).is_err());
    assert!(!dirs.manifest_file("probe").exists());

    // All required, the optional one with its extra confirmation, and the remote.
    let mut yes = prompter("y\ny\nyes\ny\n");
    manager.install(&file, Some(&mut yes)).unwrap();
    let shown = String::from_utf8(yes.out).unwrap();
    for expected in [
        "ws.git.write (risk: HIGH)",
        "fs.write:${PROJECT_ROOTS} (risk: HIGHEST)",
        "  repository: app",
        url,
    ] {
        assert!(shown.contains(expected), "{expected}: {shown}");
    }
    let approved = RemoteStore::new(&dirs)
        .approved("probe", &env.root, "app")
        .unwrap();
    assert_eq!(approved.as_deref(), Some(url));

    assert!(ok(&home, &root, &["plugin", "list"]).contains("probe 0.1.0  [granted]"));
    let status = ok(&home, &root, &["plugin", "status", "probe"]);
    assert!(status.contains("(matches)"), "{status}");
    assert!(
        status.contains(url),
        "approved remotes are listed: {status}"
    );
    assert!(ok(&home, &root, &["--help"]).contains("Manage plugins"));
    assert!(ok(&home, &root, &["plugin", "doctor"]).contains("PASS  probe: ready"));
    let report = ok(&home, &root, &["doctor"]);
    assert!(report.contains("probe: ready"), "{report}");

    ok(
        &home,
        &root,
        &["plugin", "revoke", "probe", "fs.write:${PROJECT_ROOTS}"],
    );
    ok(&home, &root, &["plugin", "disable", "probe"]);
    assert!(ok(&home, &root, &["plugin", "list"]).contains("[revoked]"));
    let audit = ok(&home, &root, &["plugin", "audit", "probe"]);
    for kind in ["Install", "Grant", "Revoke"] {
        assert!(audit.contains(kind), "{kind}: {audit}");
    }
    // Disabling forgot the remote too, so granting again asks for it again.
    assert!(RemoteStore::new(&dirs).list("probe").unwrap().is_empty());
    let mut again = prompter("y\nn\nn\n");
    manager.grant("probe", Some(&mut again)).unwrap();
    assert!(String::from_utf8(again.out).unwrap().contains(url));
    assert!(RemoteStore::new(&dirs).list("probe").unwrap().is_empty());

    // Declining an update leaves the installed one as it was. A look-alike name and a
    // token in the URL are never shown raw.
    let installed = fs::read_to_string(dirs.manifest_file("probe")).unwrap();
    let mut update = manifest.clone();
    update["version"] = json!("9\u{202e}9");
    update["autostart"] = json!(true);
    fs::write(&file, update.to_string()).unwrap();
    let mut declined = prompter("n\n");
    assert!(manager.install(&file, Some(&mut declined)).is_err());
    let shown = String::from_utf8(declined.out).unwrap();
    for expected in [
        "REPLACES",
        "runs in the background",
        "adds commands: probe-cli",
        "\\u{202e}",
    ] {
        assert!(shown.contains(expected), "{expected}: {shown}");
    }
    assert_eq!(
        fs::read_to_string(dirs.manifest_file("probe")).unwrap(),
        installed
    );
    fs::write(&file, manifest.to_string()).unwrap();
    git(
        &env.root.join(".bare/app.git"),
        &[
            "config",
            "remote.origin.url",
            "https://me:s3cret@example.com/r",
        ],
    );
    let mut secret = prompter("y\ny\nyes\n");
    let message = manager.grant("probe", Some(&mut secret)).unwrap();
    assert!(message.contains("password or token"), "{message}");
    assert!(!String::from_utf8(secret.out).unwrap().contains("s3cret"));

    // A grant the sandbox cannot honour keeps the plugin from starting at all.
    let mut broken = manifest.clone();
    broken["id"] = json!("greedy");
    broken["commands"] = json!([]);
    broken["autostart"] = json!(true);
    broken["permissions"] = json!({"required": [format!("fs.read:{}", dirs.config.display())]});
    let text = broken.to_string();
    let parsed = ws_plugin_api::Manifest::from_json(&text).unwrap();
    fs::write(dirs.manifest_file("greedy"), &text).unwrap();
    let asked: Vec<_> = parsed.all_permissions().cloned().collect();
    GrantStore::new(dirs.grants_file())
        .grant(&parsed, &asked, 1)
        .unwrap();
    env.host = ws_plugin_host::runtime::HostRuntime::new(
        ws_plugin_host::supervisor::SupervisorConfig::new(dirs.clone()),
        std::sync::Arc::new(Vec::new),
    );
    env.host.start();
    env.host.shutdown();
    let audit = ok(&home, &root, &["plugin", "audit", "greedy"]);
    assert!(audit.contains("SandboxFailure"), "{audit}");
    assert!(!audit.contains("Start"), "{audit}");
    let out = ws(&home, &root, &["plugin", "doctor"]);
    assert!(!out.status.success(), "{out:?}");

    // With no terminal the data is kept.
    fs::create_dir_all(dirs.plugin_data("probe")).unwrap();
    assert!(ok(&home, &root, &["plugin", "uninstall", "probe"]).contains("kept"));
    assert!(dirs.plugin_data("probe").is_dir());
    ok(&home, &root, &["plugin", "uninstall", "greedy"]);
    assert!(!dirs.manifest_file("probe").exists());
    assert!(!GrantStore::new(dirs.grants_file())
        .load()
        .unwrap()
        .contains_key("probe"));

    // Removal proof.
    assert_eq!(ok(&home, &root, &["--help"]), help);
    assert_eq!(ok(&home, &root, &["completion", "zsh"]), zsh);
}
