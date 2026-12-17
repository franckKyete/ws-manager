use std::collections::BTreeSet;

use regex::Regex;

use crate::toolchain::sys_pkg::{format_manual_install_command, map_canonical_packages, PkgManager};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HintKind {
    SystemPackage,
    MiseTool,
    PhpExtension,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingDepHint {
    pub kind: HintKind,
    pub name: String,
    pub reason: String,
    pub ws_project_snippet: String,
    pub worker_install_hint: Option<String>,
}

struct HintCollector {
    pm: PkgManager,
    hints: Vec<MissingDepHint>,
    seen: BTreeSet<(String, String)>,
}

impl HintCollector {
    fn new(pm: PkgManager) -> Self {
        Self {
            pm,
            hints: Vec::new(),
            seen: BTreeSet::new(),
        }
    }

    fn push_sys(&mut self, canonical: &str, reason: String) {
        if !self.seen.insert(("sys".to_string(), canonical.to_string())) {
            return;
        }
        let distro_pkgs = map_canonical_packages(self.pm, &[canonical.to_string()]);
        let install_cmd = format_manual_install_command(self.pm, &distro_pkgs);
        self.hints.push(MissingDepHint {
            kind: HintKind::SystemPackage,
            name: canonical.to_string(),
            reason,
            ws_project_snippet: format!("toolchain:\n  system_packages:\n    - {}", canonical),
            worker_install_hint: Some(install_cmd),
        });
    }

    fn push_tool(&mut self, tool: &str, version: &str, reason: String) {
        if !self.seen.insert(("tool".to_string(), tool.to_string())) {
            return;
        }
        self.hints.push(MissingDepHint {
            kind: HintKind::MiseTool,
            name: format!("{}@{}", tool, version),
            reason,
            ws_project_snippet: format!("toolchain:\n  tools:\n    {}: \"{}\"", tool, version),
            worker_install_hint: Some(format!("mise use -g {}@{}", tool, version)),
        });
    }

    fn push_php_ext(&mut self, ext: &str, reason: String) {
        if !self.seen.insert(("phpext".to_string(), ext.to_string())) {
            return;
        }
        self.hints.push(MissingDepHint {
            kind: HintKind::PhpExtension,
            name: ext.to_string(),
            reason,
            ws_project_snippet: format!("toolchain:\n  php_extensions:\n    - {}", ext),
            worker_install_hint: None,
        });
    }
}

/// Analyze failed command output for missing system libraries, CLI binaries, C headers,
/// or PHP extensions, returning deduplicated actionable hints.
pub fn analyze_failure(output: &str, pkg_manager: Option<&str>) -> Vec<MissingDepHint> {
    let pm = pkg_manager
        .and_then(PkgManager::from_str_opt)
        .unwrap_or(PkgManager::Apt);

    let mut col = HintCollector::new(pm);

    // 1. Linker missing libraries: `cannot find -l<lib>` / `unable to find library -l<lib>`
    if let Ok(re) = Regex::new(r"(?:cannot find|unable to find library)\s+-l([a-zA-Z0-9_+-]+)") {
        for cap in re.captures_iter(output) {
            let lib = &cap[1];
            let canonical = match lib {
                "sqlite3" => Some("libsqlite3-dev"),
                "ssl" | "crypto" => Some("libssl-dev"),
                "pq" => Some("libpq-dev"),
                "z" => Some("zlib-dev"),
                "mysqlclient" => Some("libmysqlclient-dev"),
                "zip" => Some("libzip-dev"),
                "curl" => Some("libcurl-dev"),
                "xml2" => Some("libxml2-dev"),
                _ => None,
            };
            if let Some(pkg) = canonical {
                col.push_sys(pkg, format!("Linker could not find library '-l{}'", lib));
            }
        }
    }

    // 2. Missing C headers: `fatal error: <header>: No such file or directory`
    if let Ok(re) = Regex::new(r"fatal error:\s*([^\s:]+):\s*No such file or directory") {
        for cap in re.captures_iter(output) {
            let hdr = &cap[1];
            let canonical = match hdr {
                "sqlite3.h" => Some("libsqlite3-dev"),
                "openssl/ssl.h" | "openssl/evp.h" => Some("libssl-dev"),
                "libpq-fe.h" => Some("libpq-dev"),
                "zlib.h" => Some("zlib-dev"),
                "curl/curl.h" => Some("libcurl-dev"),
                _ => None,
            };
            if let Some(pkg) = canonical {
                col.push_sys(pkg, format!("Compiler header '{}' not found", hdr));
            }
        }
    }

    // 3. Missing CLI binaries: `<bin>: command not found` or `<bin>: not found`
    if let Ok(re) = Regex::new(r"(?m)(?:^|:\s*)([a-zA-Z0-9_.-]+):\s*(?:command )?not found") {
        for cap in re.captures_iter(output) {
            let bin = &cap[1];
            match bin {
                "psql" | "pg_dump" => {
                    col.push_sys("postgresql-client", format!("'{}' not found", bin))
                }
                "mysql" | "mysqldump" => {
                    col.push_sys("mysql-client", format!("'{}' not found", bin))
                }
                "pkg-config" => col.push_sys("pkg-config", "'pkg-config' not found".to_string()),
                "cc" | "gcc" | "g++" | "make" => col.push_sys(
                    "build-essential",
                    format!("C/C++ build tool '{}' not found", bin),
                ),
                "unzip" => col.push_sys("unzip", "'unzip' not found".to_string()),
                "composer" => col.push_tool("composer", "2", "'composer' not found".to_string()),
                "bun" | "bunx" => col.push_tool("bun", "latest", format!("'{}' not found", bin)),
                "node" | "npm" | "npx" => {
                    col.push_tool("node", "22", format!("'{}' not found", bin))
                }
                "php" => col.push_tool("php", "8.3", "'php' not found".to_string()),
                "cargo" | "rustc" => {
                    col.push_tool("rust", "stable", format!("'{}' not found", bin))
                }
                "python3" | "pip" => {
                    col.push_tool("python", "3.12", format!("'{}' not found", bin))
                }
                "go" => col.push_tool("go", "latest", "'go' not found".to_string()),
                _ => {}
            }
        }
    }

    // 4. Java / JAVA_HOME missing
    if output.contains("JAVA_HOME is not set") || output.contains("no 'java' command could be found") {
        col.push_tool(
            "java",
            "temurin-17",
            "JAVA_HOME is not set and 'java' was not found on PATH".to_string(),
        );
    }

    // 5. PHP missing driver/extensions
    if output.contains("could not find driver") {
        col.push_php_ext("pdo_pgsql", "PHP PDO database driver not loaded".to_string());
        col.push_php_ext("pdo_mysql", "PHP PDO database driver not loaded".to_string());
    }
    if output.contains("Class \"Redis\" not found") || output.contains("Class 'Redis' not found") {
        col.push_php_ext("redis", "PHP Redis extension not loaded".to_string());
    }

    // 5. mise registry / version lookup failures
    if let Ok(re) = Regex::new(r"mise ERROR\s+([a-zA-Z0-9_./:-]+)\s+not found in mise tool registry") {
        for cap in re.captures_iter(output) {
            let tool = &cap[1];
            col.push_tool(
                &format!("github:<owner>/{}", tool),
                "latest",
                format!(
                    "'{}' is not a built-in mise shorthand — qualify it with a backend (e.g. npm:{}, cargo:{}, ubi:<owner>/{}, or github:<owner>/{})",
                    tool, tool, tool, tool, tool
                ),
            );
        }
    }

    col.hints
}

pub fn format_failure_hints(hints: &[MissingDepHint]) -> Option<String> {
    if hints.is_empty() {
        return None;
    }
    let mut lines = vec![
        "Detected likely missing dependency on the worker:".to_string(),
    ];
    for h in hints {
        lines.push(format!("  • {} — {}", h.name, h.reason));
        if let Some(ref cmd) = h.worker_install_hint {
            lines.push(format!("    Worker install: {}", cmd));
        }
        lines.push(format!(
            "    Or declare in ws-project.yml:\n      {}",
            h.ws_project_snippet.replace('\n', "\n      ")
        ));
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_analyze_linker_and_command_failures() {
        let stderr = "error: linking with `cc` failed\n  = note: /usr/bin/ld: cannot find -lsqlite3\nbash: line 13: psql: command not found\n";
        let hints = analyze_failure(stderr, Some("apt"));
        assert!(hints.iter().any(|h| h.name == "libsqlite3-dev"));
        assert!(hints.iter().any(|h| h.name == "postgresql-client"));
        let formatted = format_failure_hints(&hints).unwrap();
        assert!(formatted.contains("sudo apt-get"));
        assert!(formatted.contains("libsqlite3-dev"));
    }

    #[test]
    fn test_analyze_header_and_php_driver() {
        let stderr = "fatal error: openssl/ssl.h: No such file or directory\nPDOException: could not find driver\n";
        let hints = analyze_failure(stderr, Some("dnf"));
        assert!(hints.iter().any(|h| h.name == "libssl-dev"));
        assert!(hints.iter().any(|h| h.name == "pdo_pgsql"));
        let formatted = format_failure_hints(&hints).unwrap();
        assert!(formatted.contains("openssl-devel"));
    }

    #[test]
    fn test_analyze_mise_registry_not_found() {
        let stderr = "mise ERROR mytool not found in mise tool registry\n";
        let hints = analyze_failure(stderr, Some("apt"));
        assert_eq!(hints.len(), 1);
        assert!(hints[0].reason.contains("npm:mytool"));
    }
}
