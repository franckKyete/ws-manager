use comfy_table::{presets::UTF8_FULL_CONDENSED, ContentArrangement, Table};
use ws_core::output::OutputHandler;
use ws_core::toolchain::{
    collect_repo_commands, parse_tool_spec, resolve_toolchain_spec, update_project_toolchain_yaml,
    ToolchainDepKind,
};
use ws_core::WorkspaceManager;

use crate::cli::ToolchainAction;
use crate::helpers::parse_repo_token;

pub fn execute_toolchain_action(
    manager: &WorkspaceManager,
    action: Option<ToolchainAction>,
) -> Result<(), String> {
    let action = action.unwrap_or(ToolchainAction::List { repo: None });

    match action {
        ToolchainAction::List { repo } => {
            let filter_repo = match repo.as_deref() {
                Some(r) => Some(parse_repo_token(manager, r)?),
                None => None,
            };

            let mut repo_names: Vec<String> = manager.config.repositories.keys().cloned().collect();
            repo_names.sort();
            if let Some(ref f) = filter_repo {
                if !repo_names.contains(f) {
                    return Err(format!("Repository '%{}' not found in this project.", f));
                }
                repo_names = vec![f.clone()];
            }

            // Pick a sample checkout directory (from current or first active workspace) for manifest detection
            let active_ws: Vec<String> = if manager.config.workspaces_dir.is_dir() {
                std::fs::read_dir(&manager.config.workspaces_dir)
                    .ok()
                    .map(|entries| {
                        let mut v: Vec<String> = entries
                            .flatten()
                            .filter(|e| e.path().is_dir())
                            .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                            .collect();
                        v.sort();
                        v
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            let mut table = Table::new();
            table
                .load_preset(UTF8_FULL_CONDENSED)
                .set_content_arrangement(ContentArrangement::Dynamic);
            table.set_header(vec!["Repo", "mise Tools", "System Packages", "PHP Exts"]);

            for r_name in repo_names {
                let repo_cfg = &manager.config.repositories[&r_name];
                let sample_checkout = active_ws.iter().find_map(|ws_n| {
                    let p = manager
                        .config
                        .workspaces_dir
                        .join(ws_n)
                        .join(&repo_cfg.checkout);
                    if p.is_dir() {
                        Some(p)
                    } else {
                        None
                    }
                });
                let extra_cmds = collect_repo_commands(&manager.config, Some(repo_cfg));
                let spec = resolve_toolchain_spec(
                    &manager.config.project_root,
                    manager.config.toolchain.as_ref(),
                    repo_cfg.toolchain.as_ref(),
                    sample_checkout.as_deref(),
                    &extra_cmds,
                );
                let tools_str = if spec.tools.is_empty() {
                    "-".to_string()
                } else {
                    spec.tools
                        .iter()
                        .map(|(k, v)| format!("{}@{}", k, v))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let pkgs_str = if spec.system_packages.is_empty() {
                    "-".to_string()
                } else {
                    spec.system_packages.join(", ")
                };
                let exts_str = if spec.php_extensions.is_empty() {
                    "-".to_string()
                } else {
                    spec.php_extensions.join(", ")
                };
                table.add_row(vec![format!("%{}", r_name), tools_str, pkgs_str, exts_str]);
            }

            println!("{table}");
            Ok(())
        }
        ToolchainAction::Add {
            spec,
            repo,
            sys,
            php_ext,
        } => {
            let repo_name = match repo.as_deref() {
                Some(r) => Some(parse_repo_token(manager, r)?),
                None => None,
            };
            let config_path = manager
                .config
                .config_file_path
                .clone()
                .unwrap_or_else(|| manager.config.project_root.join("ws-project.yml"));

            let (kind, name, ver_opt, label) = if sys {
                (
                    ToolchainDepKind::SystemPackage,
                    spec.trim().to_string(),
                    None,
                    format!("system package '{}'", spec.trim()),
                )
            } else if php_ext {
                (
                    ToolchainDepKind::PhpExtension,
                    spec.trim().to_string(),
                    None,
                    format!("PHP extension '{}'", spec.trim()),
                )
            } else {
                let (t_name, t_ver) = parse_tool_spec(&spec);
                (
                    ToolchainDepKind::Tool,
                    t_name.clone(),
                    Some(t_ver.clone()),
                    format!("mise tool '{}@{}'", t_name, t_ver),
                )
            };

            update_project_toolchain_yaml(
                &config_path,
                repo_name.as_deref(),
                kind,
                &name,
                ver_opt.as_deref(),
                true,
            )
            .map_err(|e| e.to_string())?;

            let scope_label = match repo_name {
                Some(ref r) => format!("repo %{}", r),
                None => "project root".to_string(),
            };
            OutputHandler::print_success(&format!(
                "Added {} to {} in {}",
                label,
                scope_label,
                config_path.display()
            ));
            Ok(())
        }
        ToolchainAction::Remove {
            name,
            repo,
            sys,
            php_ext,
        } => {
            let repo_name = match repo.as_deref() {
                Some(r) => Some(parse_repo_token(manager, r)?),
                None => None,
            };
            let config_path = manager
                .config
                .config_file_path
                .clone()
                .unwrap_or_else(|| manager.config.project_root.join("ws-project.yml"));

            let kind = if sys {
                ToolchainDepKind::SystemPackage
            } else if php_ext {
                ToolchainDepKind::PhpExtension
            } else {
                ToolchainDepKind::Tool
            };

            let removed = update_project_toolchain_yaml(
                &config_path,
                repo_name.as_deref(),
                kind,
                name.trim(),
                None,
                false,
            )
            .map_err(|e| e.to_string())?;

            if removed {
                OutputHandler::print_success(&format!(
                    "Removed '{}' from {}",
                    name.trim(),
                    config_path.display()
                ));
                Ok(())
            } else {
                Err(format!(
                    "'{}' was not declared in {}",
                    name.trim(),
                    config_path.display()
                ))
            }
        }
    }
}
