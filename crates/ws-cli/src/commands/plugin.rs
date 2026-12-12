//! Commands contributed by plugins. They run in the same sandbox as the daemon's plugins,
//! on the user's terminal. Plugins need Linux; elsewhere there are none.

use clap::{Arg, ArgMatches, Command, CommandFactory};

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

/// The `(name, about)` of every command of the installed plugins.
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
    registry
        .plugins
        .values()
        .flat_map(|m| &m.commands)
        .map(|c| (c.name.clone(), c.about.clone()))
        .collect()
}

#[cfg(not(target_os = "linux"))]
pub fn installed_commands() -> Vec<(String, String)> {
    vec![]
}

pub fn augment(mut cli: Command, commands: &[(String, String)]) -> Command {
    for (name, about) in commands {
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
pub fn run(name: &str, matches: &ArgMatches) -> i32 {
    use std::sync::Arc;
    use ws_plugin_host::paths::PluginDirs;
    use ws_plugin_host::runtime::run_plugin_command;
    use ws_plugin_host::supervisor::SupervisorConfig;

    let args: Vec<String> = matches
        .get_many::<String>("args")
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    let result = (|| {
        let dirs = PluginDirs::from_user_dirs().ok_or("no home directory")?;
        let mut config = SupervisorConfig::new(dirs);
        config.reserved = reserved_names();
        let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
        let roots = || ws_core::registry::list_registered_projects(None, false);
        run_plugin_command(config, Arc::new(roots), name, &args, &cwd)
    })();
    result.unwrap_or_else(|e| {
        ws_core::output::OutputHandler::print_err(&format!("{name}: {e}"));
        1
    })
}

#[cfg(not(target_os = "linux"))]
pub fn run(_: &str, _: &ArgMatches) -> i32 {
    1
}
