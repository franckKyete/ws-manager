//! Commands contributed by plugins. They run in the same sandbox as the daemon's plugins,
//! on the user's terminal. Plugins need Linux; elsewhere there are none.

use clap::{Arg, Command, CommandFactory, Subcommand};

use crate::cli::PluginAction;

use crate::cli::Cli;

/// Names a plugin may not take: every core command and alias.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn reserved_names() -> Vec<String> {
    let cli = Cli::command();
    cli.get_subcommands()
        .flat_map(|c| c.get_all_aliases().chain([c.get_name()]))
        .chain(crate::helpers::KNOWN_COMMANDS.iter().copied())
        .chain(["plugin", "help"])
        .map(str::to_string)
        .collect()
}

/// The help of the built-in `plugin` command, listed once there is a plugin.
const MANAGEMENT: (&str, &str) = ("plugin", "Manage plugins");

/// The `(name, about)` of what installed plugins add: `plugin` itself, then their
/// commands. Empty without plugins.
#[cfg(target_os = "linux")]
pub fn installed_commands() -> Vec<(String, String)> {
    use ws_plugin_host::paths::PluginDirs;
    use ws_plugin_host::registry::Registry;

    let Some(dirs) = PluginDirs::from_user_dirs() else {
        return vec![];
    };
    // Nothing is created for users without plugins.
    if !dirs.manifests().is_dir() {
        return vec![];
    }
    let reserved = reserved_names();
    let reserved: Vec<&str> = reserved.iter().map(String::as_str).collect();
    let Ok(registry) = Registry::discover(&dirs.manifests(), &reserved) else {
        return vec![];
    };
    if registry.plugins.is_empty() && registry.problems.is_empty() {
        return vec![];
    }
    let management = (MANAGEMENT.0.to_string(), MANAGEMENT.1.to_string());
    std::iter::once(management)
        .chain(
            registry
                .plugins
                .values()
                .flat_map(|m| &m.commands)
                .map(|c| (c.name.clone(), c.about.clone())),
        )
        .collect()
}

#[cfg(not(target_os = "linux"))]
pub fn installed_commands() -> Vec<(String, String)> {
    vec![]
}

pub fn augment(mut cli: Command, commands: &[(String, String)]) -> Command {
    for (name, about) in commands {
        if name == MANAGEMENT.0 {
            let command = Command::new(name.clone()).about(about.clone());
            cli = cli.subcommand(PluginAction::augment_subcommands(command));
            continue;
        }
        cli = cli.subcommand(
            Command::new(name.clone())
                .about(about.clone())
                // Everything after the name, `--help` included, is the plugin's.
                .disable_help_flag(true)
                .arg(
                    Arg::new("args")
                        .num_args(0..)
                        .trailing_var_arg(true)
                        .allow_hyphen_values(true),
                ),
        );
    }
    cli
}

/// Run a plugin command and return the exit code.
#[cfg(target_os = "linux")]
pub fn run(name: &str, args: &[String]) -> i32 {
    use std::sync::Arc;
    use ws_plugin_host::paths::PluginDirs;
    use ws_plugin_host::runtime::run_plugin_command;
    use ws_plugin_host::supervisor::SupervisorConfig;

    let result = (|| {
        let dirs = PluginDirs::from_user_dirs().ok_or("no home directory")?;
        let mut config = SupervisorConfig::new(dirs);
        config.reserved = reserved_names();
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let roots = || ws_core::registry::list_registered_projects(None, false);
        run_plugin_command(config, Arc::new(roots), name, args, &cwd)
    })();
    result.unwrap_or_else(|e| {
        ws_core::output::OutputHandler::print_err(&format!("{name}: {e}"));
        1
    })
}

#[cfg(not(target_os = "linux"))]
pub fn run(_: &str, _: &[String]) -> i32 {
    1
}

#[cfg(target_os = "linux")]
fn manager() -> Result<ws_plugin_host::manage::Manager, String> {
    use ws_plugin_host::launch::LaunchContext;
    use ws_plugin_host::manage::Manager;
    use ws_plugin_host::paths::PluginDirs;

    Ok(Manager {
        ctx: LaunchContext {
            dirs: PluginDirs::from_user_dirs().ok_or("no home directory")?,
            project_roots: ws_core::registry::list_registered_projects(None, false),
            runtime_dir: std::env::var_os("XDG_RUNTIME_DIR").map(Into::into),
        },
        reserved: reserved_names(),
    })
}

/// `ws plugin ...`
#[cfg(target_os = "linux")]
pub fn execute_plugin(action: &PluginAction) -> Result<(), String> {
    use std::io::{BufRead, IsTerminal, Write};
    use ws_plugin_host::consent::{Prompter, TextPrompter};

    let manager = manager()?;
    // Consent is only ever given at a terminal.
    let visible = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut terminal = visible.then(|| TextPrompter {
        input: std::io::stdin().lock(),
        out: std::io::stderr(),
    });
    let mut prompter = terminal.as_mut().map(|p| p as &mut dyn Prompter);
    let message = match action {
        PluginAction::List => manager.list()?,
        PluginAction::Status { id } => manager.status(id)?,
        PluginAction::Install { manifest } => match prompter.take() {
            Some(p) => manager.install(manifest, Some(p))?,
            None => manager.install(manifest, None)?,
        },
        PluginAction::Grant { id } => match prompter.take() {
            Some(p) => manager.grant(id, Some(p))?,
            None => manager.grant(id, None)?,
        },
        PluginAction::Revoke { id, permissions } => manager.revoke(id, permissions)?,
        PluginAction::Disable { id } => manager.disable(id)?,
        PluginAction::Uninstall { id } => {
            drop(terminal);
            manager.uninstall(id, |data| {
                let stdin = std::io::stdin();
                if !stdin.is_terminal() {
                    return false;
                }
                eprint!("Also delete its data in {}? [y/N] ", data.display());
                let _ = std::io::stderr().flush();
                let mut answer = String::new();
                let _ = stdin.lock().read_line(&mut answer);
                matches!(answer.trim(), "y" | "yes")
            })?
        }
        PluginAction::Audit { id, limit } => manager
            .audit(id.as_deref(), *limit)?
            .iter()
            .map(|e| {
                let when = chrono::DateTime::from_timestamp(e.ts as i64, 0)
                    .map_or_else(|| e.ts.to_string(), |d| d.to_rfc3339());
                format!("{when}  {}  {:?}  {}\n", e.plugin, e.kind, e.detail)
            })
            .collect(),
        PluginAction::Doctor => {
            let checks = manager.doctor();
            let failed = checks.iter().filter(|c| !c.ok).count();
            for c in &checks {
                println!("  {}  {}", if c.ok { "PASS" } else { "FAIL" }, c.what);
            }
            return match failed {
                0 => Ok(()),
                n => Err(format!("{n} check(s) failed")),
            };
        }
    };
    println!("{}", message.trim_end());
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn execute_plugin(_: &PluginAction) -> Result<(), String> {
    Err("Plugins need Linux.".to_string())
}

/// The plugin section of `ws doctor`, only for users who have plugins.
#[cfg(target_os = "linux")]
pub fn doctor_checks() -> Vec<(bool, String)> {
    if installed_commands().is_empty() {
        return vec![];
    }
    let Ok(manager) = manager() else {
        return vec![];
    };
    manager
        .doctor()
        .into_iter()
        .map(|c| (c.ok, c.what))
        .collect()
}

#[cfg(not(target_os = "linux"))]
pub fn doctor_checks() -> Vec<(bool, String)> {
    vec![]
}
