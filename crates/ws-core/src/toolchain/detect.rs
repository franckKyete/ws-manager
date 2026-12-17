use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::models::{AppConfig, RepoConfig, ToolchainConfig};
use crate::toolchain::ResolvedToolchainSpec;

fn run_version_cmd(bin: &str, arg: &str) -> Option<String> {
    Command::new(bin)
        .arg(arg)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            let stdout = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if stdout.is_empty() {
                String::from_utf8_lossy(&o.stderr).trim().to_string()
            } else {
                stdout
            }
        })
}

pub fn parse_major_minor(version_output: &str) -> Option<(u32, u32)> {
    for token in version_output.split_whitespace() {
        let cleaned = token
            .trim_start_matches(['v', 'V', 'g', 'o', '"'])
            .trim_end_matches(['"', ',', ';']);
        let parts: Vec<&str> = cleaned.split('.').collect();
        if parts.len() >= 2 {
            if let (Ok(maj), Ok(min)) = (
                parts[0].parse::<u32>(),
                parts[1]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u32>(),
            ) {
                return Some((maj, min));
            }
        }
    }
    None
}

fn read_first_line_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().and_then(|s| {
        s.lines()
            .map(|l| l.trim())
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.trim_start_matches(['v', 'V']).to_string())
    })
}

fn probe_local_php_extensions() -> Vec<String> {
    let known = ["pdo_pgsql", "pdo_mysql", "redis", "zip", "intl", "bcmath", "gd"];
    let Some(out) = run_version_cmd("php", "-m") else {
        return Vec::new();
    };
    let installed: BTreeSet<String> = out
        .lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .filter(|l| !l.is_empty() && !l.starts_with('['))
        .collect();
    known
        .iter()
        .filter(|ext| installed.contains(**ext))
        .map(|s| (*s).to_string())
        .collect()
}

fn collect_run_strings_from_json(val: &serde_json::Value, out: &mut Vec<String>) {
    match val {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::String(s)) = map.get("run") {
                out.push(s.clone());
            }
            for v in map.values() {
                collect_run_strings_from_json(v, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr {
                collect_run_strings_from_json(v, out);
            }
        }
        _ => {}
    }
}

/// Collect all lifecycle/launch command strings declared for a project & repository.
pub fn collect_repo_commands(project: &AppConfig, repo: Option<&RepoConfig>) -> Vec<String> {
    let mut cmds = Vec::new();
    if let Some(ref lc) = project.lifecycle {
        collect_run_strings_from_json(lc, &mut cmds);
    }
    if let Some(rc) = repo {
        if let Some(ref launch) = rc.launch {
            cmds.push(launch.clone());
        }
        if let Some(ref lc) = rc.lifecycle {
            collect_run_strings_from_json(lc, &mut cmds);
        }
    }
    cmds
}

fn scan_text_for_commands(
    text: &str,
    source_label: &str,
    tools: &mut BTreeMap<String, String>,
    sys_pkgs: &mut BTreeSet<String>,
    sources: &mut Vec<String>,
) {
    let tokens: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
        .filter(|t| !t.is_empty())
        .collect();

    for tok in &tokens {
        match *tok {
            "psql" | "pg_dump" | "pg_restore" => {
                if sys_pkgs.insert("postgresql-client".to_string()) {
                    sources.push(format!("{} ({})", source_label, tok));
                }
            }
            "mysql" | "mysqldump" => {
                if sys_pkgs.insert("mysql-client".to_string()) {
                    sources.push(format!("{} ({})", source_label, tok));
                }
            }
            "pkg-config" => {
                if sys_pkgs.insert("pkg-config".to_string()) {
                    sources.push(format!("{} ({})", source_label, tok));
                }
            }
            "unzip" => {
                if sys_pkgs.insert("unzip".to_string()) {
                    sources.push(format!("{} ({})", source_label, tok));
                }
            }
            "composer" => {
                if !tools.contains_key("composer") {
                    tools.insert("composer".to_string(), "2".to_string());
                    sources.push(format!("{} (composer)", source_label));
                }
            }
            "bun" | "bunx" => {
                if !tools.contains_key("bun") {
                    let ver = run_version_cmd("bun", "--version")
                        .and_then(|v| parse_major_minor(&v))
                        .map(|(a, b)| format!("{}.{}", a, b))
                        .unwrap_or_else(|| "latest".to_string());
                    tools.insert("bun".to_string(), ver);
                    sources.push(format!("{} (bun)", source_label));
                }
            }
            "npm" | "npx" | "node" => {
                if !tools.contains_key("node") {
                    let ver = run_version_cmd("node", "-v")
                        .and_then(|v| parse_major_minor(&v))
                        .map(|(a, _)| a.to_string())
                        .unwrap_or_else(|| "22".to_string());
                    tools.insert("node".to_string(), ver);
                    sources.push(format!("{} ({})", source_label, tok));
                }
            }
            "java" | "javac" | "gradle" | "gradlew" => {
                if !tools.contains_key("java") {
                    tools.insert("java".to_string(), "temurin-17".to_string());
                    sources.push(format!("{} ({})", source_label, tok));
                }
            }
            _ => {}
        }
    }
}

/// Multi-signal pre-flight detection of `mise` tools, hidden OS system packages, and PHP extensions.
/// Never writes any file into the user's repository.
pub fn resolve_toolchain_spec(
    project_root: &Path,
    project_cfg: Option<&ToolchainConfig>,
    repo_cfg: Option<&ToolchainConfig>,
    repo_dir: Option<&Path>,
    extra_commands: &[String],
) -> ResolvedToolchainSpec {
    let mut tools: BTreeMap<String, String> = BTreeMap::new();
    let mut sys_pkgs: BTreeSet<String> = BTreeSet::new();
    let mut php_exts: BTreeSet<String> = BTreeSet::new();
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut sources: Vec<String> = Vec::new();

    // Always baseline git + ca-certificates
    sys_pkgs.insert("git".to_string());
    sys_pkgs.insert("ca-certificates".to_string());

    if let Some(dir) = repo_dir.filter(|d| d.is_dir()) {
        // 1. Rust (Cargo.toml / Cargo.lock / rust-toolchain.toml)
        if dir.join("Cargo.toml").is_file() {
            let ver = run_version_cmd("rustc", "--version")
                .and_then(|v| parse_major_minor(&v))
                .map(|(maj, min)| format!("{}.{}", maj, min))
                .unwrap_or_else(|| "stable".to_string());
            tools.insert("rust".to_string(), ver.clone());
            sources.push(format!("Cargo.toml (rust {})", ver));
            sys_pkgs.insert("build-essential".to_string());
            sys_pkgs.insert("pkg-config".to_string());

            // Scan Cargo.lock (and Cargo.toml) for native *-sys crates
            let lock_text = fs::read_to_string(dir.join("Cargo.lock"))
                .unwrap_or_default()
                + "\n"
                + &fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
            let native_crates = [
                ("libsqlite3-sys", "libsqlite3-dev"),
                ("rusqlite", "libsqlite3-dev"),
                ("openssl-sys", "libssl-dev"),
                ("pq-sys", "libpq-dev"),
                ("mysqlclient-sys", "libmysqlclient-dev"),
                ("libz-sys", "zlib-dev"),
            ];
            for (crate_name, pkg) in native_crates {
                if lock_text.contains(crate_name) && sys_pkgs.insert(pkg.to_string()) {
                    sources.push(format!("Cargo.lock ({} -> {})", crate_name, pkg));
                }
            }
        }

        // 2. PHP (composer.json / composer.lock / .php-version)
        if dir.join("composer.json").is_file() {
            let ver = read_first_line_trimmed(&dir.join(".php-version"))
                .or_else(|| {
                    run_version_cmd("php", "-v")
                        .and_then(|v| parse_major_minor(&v))
                        .map(|(maj, min)| format!("{}.{}", maj, min))
                })
                .unwrap_or_else(|| "8.3".to_string());
            tools.insert("php".to_string(), ver.clone());
            tools.insert("composer".to_string(), "2".to_string());
            sources.push(format!("composer.json (php {}, composer 2)", ver));

            // PHP build/runtime system libraries needed by mise/asdf-php + common extensions
            for pkg in [
                "build-essential",
                "pkg-config",
                "autoconf",
                "bison",
                "re2c",
                "unzip",
                "libxml2-dev",
                "libsqlite3-dev",
                "libcurl-dev",
                "libonig-dev",
                "libssl-dev",
                "libzip-dev",
                "libpq-dev",
                "libicu-dev",
                "libpng-dev",
                "zlib-dev",
            ] {
                sys_pkgs.insert(pkg.to_string());
            }

            // Detect PHP extensions from composer.json + local `php -m`
            let composer_text = fs::read_to_string(dir.join("composer.json")).unwrap_or_default();
            let ext_markers = [
                ("ext-pdo_pgsql", "pdo_pgsql"),
                ("ext-pgsql", "pdo_pgsql"),
                ("ext-pdo_mysql", "pdo_mysql"),
                ("ext-redis", "redis"),
                ("ext-zip", "zip"),
                ("ext-intl", "intl"),
                ("ext-bcmath", "bcmath"),
                ("ext-gd", "gd"),
            ];
            for (marker, ext) in ext_markers {
                if composer_text.contains(marker) {
                    php_exts.insert(ext.to_string());
                }
            }
            if composer_text.contains("laravel/framework") {
                for ext in ["pdo_pgsql", "pdo_mysql", "zip", "intl", "bcmath"] {
                    php_exts.insert(ext.to_string());
                }
            }
            for ext in probe_local_php_extensions() {
                php_exts.insert(ext);
            }
        }

        // 3. Bun (bun.lock / bun.lockb)
        if dir.join("bun.lock").is_file() || dir.join("bun.lockb").is_file() {
            let ver = run_version_cmd("bun", "--version")
                .and_then(|v| parse_major_minor(&v))
                .map(|(maj, min)| format!("{}.{}", maj, min))
                .unwrap_or_else(|| "latest".to_string());
            tools.insert("bun".to_string(), ver.clone());
            sources.push(format!("bun.lock (bun {})", ver));
        }

        // 4. Node.js (package.json / .nvmrc / .node-version)
        if dir.join("package.json").is_file() {
            let ver = read_first_line_trimmed(&dir.join(".nvmrc"))
                .or_else(|| read_first_line_trimmed(&dir.join(".node-version")))
                .or_else(|| {
                    run_version_cmd("node", "-v")
                        .and_then(|v| parse_major_minor(&v))
                        .map(|(maj, _)| maj.to_string())
                })
                .unwrap_or_else(|| "22".to_string());
            tools.insert("node".to_string(), ver.clone());
            sources.push(format!("package.json (node {})", ver));

            if dir.join("pnpm-lock.yaml").is_file() {
                tools.insert("pnpm".to_string(), "latest".to_string());
                sources.push("pnpm-lock.yaml (pnpm)".to_string());
            }
            if dir.join("yarn.lock").is_file() {
                tools.insert("yarn".to_string(), "latest".to_string());
                sources.push("yarn.lock (yarn)".to_string());
            }
        }

        // 5. Go (go.mod)
        if dir.join("go.mod").is_file() {
            let ver = run_version_cmd("go", "version")
                .and_then(|v| parse_major_minor(&v))
                .map(|(maj, min)| format!("{}.{}", maj, min))
                .unwrap_or_else(|| "latest".to_string());
            tools.insert("go".to_string(), ver.clone());
            sources.push(format!("go.mod (go {})", ver));
        }

        // 6. Python (pyproject.toml / requirements.txt / .python-version)
        if dir.join("pyproject.toml").is_file() || dir.join("requirements.txt").is_file() {
            let ver = read_first_line_trimmed(&dir.join(".python-version"))
                .or_else(|| {
                    run_version_cmd("python3", "--version")
                        .and_then(|v| parse_major_minor(&v))
                        .map(|(maj, min)| format!("{}.{}", maj, min))
                })
                .unwrap_or_else(|| "3.12".to_string());
            tools.insert("python".to_string(), ver.clone());
            sources.push(format!("python manifest (python {})", ver));
            if dir.join("uv.lock").is_file() {
                tools.insert("uv".to_string(), "latest".to_string());
                sources.push("uv.lock (uv)".to_string());
            }
        }

        // 7. Java / Gradle (pom.xml / build.gradle / android/build.gradle)
        if dir.join("pom.xml").is_file()
            || dir.join("build.gradle").is_file()
            || dir.join("build.gradle.kts").is_file()
            || dir.join("android").join("build.gradle").is_file()
            || dir.join("android").join("build.gradle.kts").is_file()
            || dir.join("android").join("gradlew").is_file()
        {
            tools.insert("java".to_string(), "temurin-17".to_string());
            sources.push("jvm/gradle manifest (java temurin-17)".to_string());
        }
    }

    // 8. Scan ws-project.yml lifecycle/launch commands
    for cmd in extra_commands {
        scan_text_for_commands(cmd, "ws-project.yml", &mut tools, &mut sys_pkgs, &mut sources);
    }

    // 9. Scan project-level scripts/ directory
    let scripts_dir = project_root.join("scripts");
    if scripts_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&scripts_dir) {
            let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                if p.is_file() {
                    if let Ok(content) = fs::read_to_string(&p) {
                        let label = format!(
                            "scripts/{}",
                            p.file_name().unwrap_or_default().to_string_lossy()
                        );
                        scan_text_for_commands(
                            &content,
                            &label,
                            &mut tools,
                            &mut sys_pkgs,
                            &mut sources,
                        );
                    }
                }
            }
        }
    }

    // 10. Merge explicit ws-project.yml toolchain: overrides (project < repo)
    let mut workspace_scoped = false;
    for (cfg_opt, label) in [(project_cfg, "ws-project.yml"), (repo_cfg, "repo toolchain")] {
        if let Some(cfg) = cfg_opt {
            if let Some(ref s) = cfg.scope {
                workspace_scoped = s.eq_ignore_ascii_case("workspace");
            }
            for (k, v) in &cfg.tools {
                tools.insert(k.clone(), v.clone());
                sources.push(format!("{} ({}={})", label, k, v));
            }
            for pkg in &cfg.system_packages {
                if sys_pkgs.insert(pkg.clone()) {
                    sources.push(format!("{} ({})", label, pkg));
                }
            }
            for ext in &cfg.php_extensions {
                php_exts.insert(ext.clone());
            }
            for (k, v) in &cfg.env {
                env.insert(k.clone(), v.clone());
            }
        }
    }

    let mut spec = ResolvedToolchainSpec {
        tools,
        system_packages: sys_pkgs.into_iter().collect(),
        php_extensions: php_exts.into_iter().collect(),
        env,
        workspace_scoped,
        spec_hash: String::new(),
        sources,
    };
    spec.recompute_hash();
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_detect_rust_native_sys_crates() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"app\"\n").unwrap();
        fs::write(
            dir.path().join("Cargo.lock"),
            "name = \"libsqlite3-sys\"\nname = \"openssl-sys\"\n",
        )
        .unwrap();

        let spec = resolve_toolchain_spec(dir.path(), None, None, Some(dir.path()), &[]);
        assert!(spec.tools.contains_key("rust"));
        assert!(spec.system_packages.contains(&"build-essential".to_string()));
        assert!(spec.system_packages.contains(&"pkg-config".to_string()));
        assert!(spec.system_packages.contains(&"libsqlite3-dev".to_string()));
        assert!(spec.system_packages.contains(&"libssl-dev".to_string()));
        assert_eq!(spec.spec_hash.len(), 12);
    }

    #[test]
    fn test_detect_php_node_and_scripts_psql() {
        let proj = tempfile::tempdir().unwrap();
        let repo = proj.path().join("server");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(proj.path().join("scripts")).unwrap();
        fs::write(
            repo.join("composer.json"),
            r#"{"require": {"laravel/framework": "^11.0", "ext-redis": "*"}}"#,
        )
        .unwrap();
        fs::write(repo.join("package.json"), "{}").unwrap();
        fs::write(
            proj.path().join("scripts").join("create-db.sh"),
            "#!/usr/bin/env bash\npsql -U postgres -c 'CREATE DATABASE test;'\n",
        )
        .unwrap();

        let spec = resolve_toolchain_spec(proj.path(), None, None, Some(&repo), &[]);
        assert!(spec.tools.contains_key("php"));
        assert_eq!(spec.tools.get("composer").map(|s| s.as_str()), Some("2"));
        assert!(spec.tools.contains_key("node"));
        assert!(spec.system_packages.contains(&"postgresql-client".to_string()));
        assert!(spec.php_extensions.contains(&"pdo_pgsql".to_string()));
        assert!(spec.php_extensions.contains(&"redis".to_string()));
    }

    #[test]
    fn test_explicit_toolchain_override_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let mut proj_tools = HashMap::new();
        proj_tools.insert("node".to_string(), "20".to_string());
        let proj_cfg = ToolchainConfig {
            tools: proj_tools,
            system_packages: vec!["libpq-dev".to_string()],
            ..Default::default()
        };
        let mut repo_tools = HashMap::new();
        repo_tools.insert("node".to_string(), "22".to_string());
        let repo_cfg = ToolchainConfig {
            tools: repo_tools,
            system_packages: vec!["postgresql-client".to_string()],
            ..Default::default()
        };

        let spec = resolve_toolchain_spec(
            dir.path(),
            Some(&proj_cfg),
            Some(&repo_cfg),
            None,
            &[],
        );
        assert_eq!(spec.tools.get("node").map(|s| s.as_str()), Some("22"));
        assert!(spec.system_packages.contains(&"libpq-dev".to_string()));
        assert!(spec.system_packages.contains(&"postgresql-client".to_string()));
    }
}
