//! Plugin CLI commands and `plugin.call`, through the real `ws` binary with no daemon.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::*;
use serde_json::{json, Value};
use ws_plugin_host::grants::GrantStore;
use ws_plugin_host::paths::PluginDirs;

struct Cli<'a> {
    home: &'a Path,
}

impl Cli<'_> {
    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(ws_binary());
        cmd.args(args)
            .env("HOME", self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_DATA_HOME", self.home.join("data"))
            .current_dir(self.home);
        cmd
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = self
            .command(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that does not read its input may already be gone.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn stdout(&self, args: &[&str]) -> String {
        String::from_utf8(self.run(args, "").stdout).unwrap()
    }

    /// The response the plugin got to a `plugin.call`.
    fn call(&self, args: &[&str]) -> Value {
        let out = self.run(args, "");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    }
}

/// Parameters for a chain of relays through `path`, ending in an echo.
fn relay(path: &[&str]) -> Value {
    match path {
        [last] => json!({"plugin": last, "method": "probe.echo", "params": {"end": true}}),
        [next, rest @ ..] => {
            json!({"plugin": next, "method": "probe.relay", "params": relay(rest)})
        }
        [] => unreachable!(),
    }
}

#[test]
fn plugins_add_commands_and_call_each_other() {
    let built = Command::new(env!("CARGO"))
        .args(["build", "--quiet", "-p", "ws-cli"])
        .status()
        .unwrap();
    assert!(built.success() && ws_binary().is_file(), "cannot build ws");

    let mut env = Env::new();
    let cli_home = env.home.clone();
    let cli = Cli { home: &cli_home };
    env.dirs = PluginDirs::new(cli_home.join("config/ws"), cli_home.join("data/ws"));
    let help = cli.stdout(&["--help"]);
    let zsh = cli.stdout(&["completion", "zsh"]);
    let bash = cli.stdout(&["completion", "bash"]);
    let fish = cli.stdout(&["completion", "fish"]);
    assert!(!help.contains("probe-cli"));

    let secret = cli_home.join(".ssh/id_rsa").display().to_string();
    // `n0` calls `n1`, ... `n9`; `n0` may also be called back by `n1`, to make a cycle.
    let ids: Vec<String> = (0..10).map(|i| format!("n{i}")).collect();
    for (i, id) in ids.iter().enumerate() {
        let next = format!("ws.plugin.call:n{}", (i + 1) % 10);
        let mut permissions = vec![next.as_str()];
        if i == 1 {
            permissions.push("ws.plugin.call:n0");
        }
        let extra = json!({
            "autostart": false,
            "rpc_methods": ["probe.echo", "probe.relay"],
            "commands": if i == 0 {
                json!([{"name": "probe-cli", "about": "Exercise the probe plugin"}])
            } else {
                json!([])
            },
        });
        env.install_with(id, json!({}), &permissions, extra);
    }

    // Help and completion gain exactly the plugin's command.
    let with = cli.stdout(&["--help"]);
    assert!(with.contains("probe-cli") && with.contains("Exercise the probe plugin"));
    let added: Vec<&str> = with.lines().filter(|l| !help.contains(*l)).collect();
    // The command, and `plugin` for managing it.
    assert_eq!(added.len(), 2, "{added:?}");
    assert!(cli
        .stdout(&["completion", "zsh"])
        .contains("'probe-cli:Exercise the probe plugin'"));
    assert!(cli.stdout(&["completion", "bash"]).contains("probe-cli "));
    assert!(cli
        .stdout(&["completion", "fish"])
        .contains("-a \"probe-cli\""));

    // stdio and the exit code pass through, and so does every argument.
    let out = cli.run(
        &["probe-cli", "echo", "7", "--help", "-x", "a b"],
        "typed\n",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    assert!(
        stdout.contains(r#"args=["--help", "-x", "a b"]"#),
        "{stdout}"
    );
    assert!(stdout.contains("stdin=typed"), "{stdout}");
    let here = format!("cwd={}\n", cli_home.display());
    assert!(stdout.contains(&here), "{stdout}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("to stderr"));
    let out = cli.run(&["@somewhere", "probe-cli", "echo", "0"], "");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("workspace=@somewhere"),
        "{out:?}"
    );

    let stdout = cli.stdout(&["probe-cli", "echo", "0", "--", "a", "--", "b"]);
    assert!(
        stdout.contains(r#"args=["--", "a", "--", "b"]"#),
        "{stdout}"
    );
    let out = cli.run(&["-v", "probe-cli", "echo", "0"], "");
    assert!(
        !out.status.success(),
        "options before a plugin command: {out:?}"
    );

    // The same sandbox as under the daemon: no looser CLI mode.
    assert_ne!(cli.stdout(&["probe-cli", "read", &secret]).trim(), "\"ok\"");

    // Being run from a directory grants nothing in it.
    assert_ne!(
        cli.stdout(&["probe-cli", "read", ".bashrc"]).trim(),
        "\"ok\""
    );

    // Large parameters arrive.
    let big = json!({"blob": "x".repeat(100_000)}).to_string();
    let reply = cli.call(&["probe-cli", "call", "n1", "probe.echo", &big]);
    assert_eq!(
        reply["result"]["params"]["blob"].as_str().map(str::len),
        Some(100_000)
    );

    // Calls work, and name the caller.
    let reply = cli.call(&["probe-cli", "call", "n1", "probe.echo", "{\"a\":1}"]);
    assert_eq!(reply["result"], json!({"params": {"a": 1}, "caller": "n0"}));
    // Only the named callee, and only declared methods.
    let reply = cli.call(&["probe-cli", "call", "n2", "probe.echo", "{}"]);
    assert_eq!(reply["error"]["code"], "capability_denied", "{reply}");
    let reply = cli.call(&["probe-cli", "call", "n1", "probe.secret", "{}"]);
    assert_eq!(reply["error"]["code"], "unknown_method", "{reply}");

    let nested = |path: &[&str]| {
        let first = relay(path);
        cli.call(&[
            "probe-cli",
            "call",
            first["plugin"].as_str().unwrap(),
            first["method"].as_str().unwrap(),
            &first["params"].to_string(),
        ])
    };
    let reply = nested(&["n1", "n0"]);
    assert_eq!(reply["error"]["code"], "conflict", "{reply}");
    assert!(reply["error"]["message"]
        .as_str()
        .unwrap()
        .contains("cycle"));
    // Eight calls deep is allowed; a ninth is not.
    let names: Vec<&str> = ids.iter().map(String::as_str).collect();
    let reply = nested(&names[1..=8]);
    assert_eq!(reply["result"]["caller"], "n7", "{reply}");
    let reply = nested(&names[1..=9]);
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("deeply"),
        "{reply}"
    );
    let audit = fs::read_to_string(env.dirs.audit_file()).unwrap();
    assert!(audit.contains("probe.echo by n0"), "calls are audited");

    // Ctrl-C ends a command that has no handler of its own.
    let mut child = cli
        .command(&["probe-cli", "sleep"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line, "sleeping\n");
    let started = Instant::now();
    // SAFETY: signalling our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(130));
    assert!(started.elapsed() < Duration::from_secs(5));

    // Ignored signals stay ignored, as under `nohup`.
    let mut command = cli.command(&["probe-cli", "sleep"]);
    // SAFETY: `signal` is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = command.stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    // SAFETY: signalling our own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGHUP) };
    std::thread::sleep(Duration::from_millis(500));
    assert!(child.try_wait().unwrap().is_none(), "SIGHUP was ignored");
    child.kill().unwrap();
    child.wait().unwrap();

    // A running command stops when its grant is taken away.
    let mut child = cli
        .command(&["probe-cli", "poll"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    reader.read_line(&mut line).unwrap();
    assert_eq!(line, "polling\n");
    let started = Instant::now();
    GrantStore::new(env.dirs.grants_file())
        .revoke_all("n0")
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(1));
    assert!(started.elapsed() < Duration::from_secs(5));

    // Removing the manifests gives back exactly the original output.
    fs::remove_dir_all(env.dirs.manifests()).unwrap();
    assert_eq!(cli.stdout(&["--help"]), help);
    assert_eq!(cli.stdout(&["completion", "zsh"]), zsh);
    assert_eq!(cli.stdout(&["completion", "bash"]), bash);
    assert_eq!(cli.stdout(&["completion", "fish"]), fish);
}
