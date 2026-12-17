use std::collections::BTreeSet;

use crate::worker::ssh::shell_escape;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PkgManager {
    Apt,
    Dnf,
    Pacman,
    Apk,
}

impl PkgManager {
    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "apt" | "apt-get" => Some(Self::Apt),
            "dnf" | "yum" => Some(Self::Dnf),
            "pacman" => Some(Self::Pacman),
            "apk" => Some(Self::Apk),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Apt => "apt",
            Self::Dnf => "dnf",
            Self::Pacman => "pacman",
            Self::Apk => "apk",
        }
    }
}

/// Map a canonical logical package name to distro-specific package name(s).
pub fn map_canonical_package(pkg_mgr: PkgManager, canonical: &str) -> Vec<String> {
    let c = canonical.trim();
    let mapped: &[&str] = match (pkg_mgr, c) {
        (PkgManager::Apt, "build-essential") => &["build-essential"],
        (PkgManager::Dnf, "build-essential") => &["gcc", "gcc-c++", "make"],
        (PkgManager::Pacman, "build-essential") => &["base-devel"],
        (PkgManager::Apk, "build-essential") => &["build-base"],

        (PkgManager::Apt, "pkg-config") => &["pkg-config"],
        (PkgManager::Dnf, "pkg-config") => &["pkgconf-pkg-config"],
        (PkgManager::Pacman, "pkg-config") => &["pkgconf"],
        (PkgManager::Apk, "pkg-config") => &["pkgconfig"],

        (PkgManager::Apt, "libssl-dev") => &["libssl-dev"],
        (PkgManager::Dnf, "libssl-dev") => &["openssl-devel"],
        (PkgManager::Pacman, "libssl-dev") => &["openssl"],
        (PkgManager::Apk, "libssl-dev") => &["openssl-dev"],

        (PkgManager::Apt, "libsqlite3-dev") => &["libsqlite3-dev"],
        (PkgManager::Dnf, "libsqlite3-dev") => &["sqlite-devel"],
        (PkgManager::Pacman, "libsqlite3-dev") => &["sqlite"],
        (PkgManager::Apk, "libsqlite3-dev") => &["sqlite-dev"],

        (PkgManager::Apt, "libpq-dev") => &["libpq-dev"],
        (PkgManager::Dnf, "libpq-dev") => &["libpq-devel"],
        (PkgManager::Pacman, "libpq-dev") => &["postgresql-libs"],
        (PkgManager::Apk, "libpq-dev") => &["libpq-dev"],

        (PkgManager::Apt, "libmysqlclient-dev") => &["default-libmysqlclient-dev"],
        (PkgManager::Dnf, "libmysqlclient-dev") => &["mariadb-connector-c-devel"],
        (PkgManager::Pacman, "libmysqlclient-dev") => &["mariadb-libs"],
        (PkgManager::Apk, "libmysqlclient-dev") => &["mariadb-connector-c-dev"],

        (PkgManager::Apt, "libzip-dev") => &["libzip-dev"],
        (PkgManager::Dnf, "libzip-dev") => &["libzip-devel"],
        (PkgManager::Pacman, "libzip-dev") => &["libzip"],
        (PkgManager::Apk, "libzip-dev") => &["libzip-dev"],

        (PkgManager::Apt, "libicu-dev") => &["libicu-dev"],
        (PkgManager::Dnf, "libicu-dev") => &["libicu-devel"],
        (PkgManager::Pacman, "libicu-dev") => &["icu"],
        (PkgManager::Apk, "libicu-dev") => &["icu-dev"],

        (PkgManager::Apt, "libxml2-dev") => &["libxml2-dev"],
        (PkgManager::Dnf, "libxml2-dev") => &["libxml2-devel"],
        (PkgManager::Pacman, "libxml2-dev") => &["libxml2"],
        (PkgManager::Apk, "libxml2-dev") => &["libxml2-dev"],

        (PkgManager::Apt, "libcurl-dev") => &["libcurl4-openssl-dev"],
        (PkgManager::Dnf, "libcurl-dev") => &["libcurl-devel"],
        (PkgManager::Pacman, "libcurl-dev") => &["curl"],
        (PkgManager::Apk, "libcurl-dev") => &["curl-dev"],

        (PkgManager::Apt, "libonig-dev") => &["libonig-dev"],
        (PkgManager::Dnf, "libonig-dev") => &["oniguruma-devel"],
        (PkgManager::Pacman, "libonig-dev") => &["oniguruma"],
        (PkgManager::Apk, "libonig-dev") => &["oniguruma-dev"],

        (PkgManager::Apt, "zlib-dev") => &["zlib1g-dev"],
        (PkgManager::Dnf, "zlib-dev") => &["zlib-devel"],
        (PkgManager::Pacman, "zlib-dev") => &["zlib"],
        (PkgManager::Apk, "zlib-dev") => &["zlib-dev"],

        (PkgManager::Apt, "libpng-dev") => &["libpng-dev"],
        (PkgManager::Dnf, "libpng-dev") => &["libpng-devel"],
        (PkgManager::Pacman, "libpng-dev") => &["libpng"],
        (PkgManager::Apk, "libpng-dev") => &["libpng-dev"],

        (PkgManager::Apt, "postgresql-client") => &["postgresql-client"],
        (PkgManager::Dnf, "postgresql-client") => &["postgresql"],
        (PkgManager::Pacman, "postgresql-client") => &["postgresql"],
        (PkgManager::Apk, "postgresql-client") => &["postgresql-client"],

        (PkgManager::Apt, "mysql-client") => &["default-mysql-client"],
        (PkgManager::Dnf, "mysql-client") => &["mariadb"],
        (PkgManager::Pacman, "mysql-client") => &["mariadb-clients"],
        (PkgManager::Apk, "mysql-client") => &["mariadb-client"],

        // Pass-through for standard / user-specified package names
        (_, other) => return vec![other.to_string()],
    };
    mapped.iter().map(|s| (*s).to_string()).collect()
}

pub fn map_canonical_packages(pkg_mgr: PkgManager, canonical: &[String]) -> Vec<String> {
    let mut out = BTreeSet::new();
    for pkg in canonical {
        for mapped in map_canonical_package(pkg_mgr, pkg) {
            if !mapped.is_empty() {
                out.insert(mapped);
            }
        }
    }
    out.into_iter().collect()
}

/// Format a copy-pasteable manual install command for the worker owner.
pub fn format_manual_install_command(pkg_mgr: PkgManager, distro_pkgs: &[String]) -> String {
    if distro_pkgs.is_empty() {
        return String::new();
    }
    let list = distro_pkgs.join(" ");
    match pkg_mgr {
        PkgManager::Apt => format!("sudo apt-get update && sudo apt-get install -y {}", list),
        PkgManager::Dnf => format!("sudo dnf install -y {}", list),
        PkgManager::Pacman => format!("sudo pacman -Sy --noconfirm {}", list),
        PkgManager::Apk => format!("sudo apk add --no-cache {}", list),
    }
}

/// Build a shell snippet that prints any missing distro packages (one per line) without using sudo.
pub fn build_sys_pkg_missing_check_script(pkg_mgr: PkgManager, canonical: &[String]) -> String {
    let pkgs = map_canonical_packages(pkg_mgr, canonical);
    if pkgs.is_empty() {
        return "true".to_string();
    }
    let escaped_list = pkgs
        .iter()
        .map(|p| shell_escape(p))
        .collect::<Vec<_>>()
        .join(" ");
    let check_expr = match pkg_mgr {
        PkgManager::Apt => "dpkg -s \"$p\" >/dev/null 2>&1",
        PkgManager::Dnf => "rpm -q \"$p\" >/dev/null 2>&1",
        PkgManager::Pacman => "pacman -Q \"$p\" >/dev/null 2>&1",
        PkgManager::Apk => "apk info -e \"$p\" >/dev/null 2>&1",
    };
    format!(
        "for p in {pkgs}; do {check} || echo \"$p\"; done",
        pkgs = escaped_list,
        check = check_expr,
    )
}

/// Build an idempotent shell script that installs ONLY missing packages via `sudo -n`.
pub fn build_sys_pkg_install_script(pkg_mgr: PkgManager, canonical: &[String]) -> String {
    let pkgs = map_canonical_packages(pkg_mgr, canonical);
    if pkgs.is_empty() {
        return "true".to_string();
    }
    let escaped_list = pkgs
        .iter()
        .map(|p| shell_escape(p))
        .collect::<Vec<_>>()
        .join(" ");
    let check_expr = match pkg_mgr {
        PkgManager::Apt => "dpkg -s \"$p\" >/dev/null 2>&1",
        PkgManager::Dnf => "rpm -q \"$p\" >/dev/null 2>&1",
        PkgManager::Pacman => "pacman -Q \"$p\" >/dev/null 2>&1",
        PkgManager::Apk => "apk info -e \"$p\" >/dev/null 2>&1",
    };
    let install_cmd = match pkg_mgr {
        PkgManager::Apt => {
            "sudo -n apt-get -o Acquire::http::Pipeline-Depth=0 -o Acquire::ForceIPv4=true -o Acquire::Retries=5 -o Acquire::http::Timeout=30 update -qq && \
             sudo -n env DEBIAN_FRONTEND=noninteractive apt-get -o Acquire::http::Pipeline-Depth=0 -o Acquire::ForceIPv4=true -o Acquire::Retries=5 -o Acquire::http::Timeout=30 install -y --no-install-recommends $MISSING"
        }
        PkgManager::Dnf => "sudo -n dnf install -y $MISSING",
        PkgManager::Pacman => "sudo -n pacman -Sy --noconfirm $MISSING",
        PkgManager::Apk => "sudo -n apk add --no-cache $MISSING",
    };
    format!(
        "set -e; MISSING=\"\"; \
         for p in {pkgs}; do {check} || MISSING=\"$MISSING $p\"; done; \
         if [ -n \"$MISSING\" ]; then {install}; fi",
        pkgs = escaped_list,
        check = check_expr,
        install = install_cmd,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_canonical_package_mapping() {
        assert_eq!(
            map_canonical_package(PkgManager::Apt, "libsqlite3-dev"),
            vec!["libsqlite3-dev"]
        );
        assert_eq!(
            map_canonical_package(PkgManager::Dnf, "libsqlite3-dev"),
            vec!["sqlite-devel"]
        );
        assert_eq!(
            map_canonical_package(PkgManager::Pacman, "build-essential"),
            vec!["base-devel"]
        );
        assert_eq!(
            map_canonical_package(PkgManager::Apk, "libssl-dev"),
            vec!["openssl-dev"]
        );
        assert_eq!(
            map_canonical_package(PkgManager::Apt, "custom-pkg"),
            vec!["custom-pkg"]
        );
    }

    #[test]
    fn test_install_script_and_manual_cmd() {
        let pkgs = vec!["libsqlite3-dev".to_string(), "postgresql-client".to_string()];
        let script = build_sys_pkg_install_script(PkgManager::Apt, &pkgs);
        assert!(script.contains("dpkg -s"));
        assert!(script.contains("sudo -n"));
        assert!(script.contains("libsqlite3-dev"));
        assert!(script.contains("postgresql-client"));

        let manual = format_manual_install_command(
            PkgManager::Dnf,
            &map_canonical_packages(PkgManager::Dnf, &pkgs),
        );
        assert!(manual.contains("sudo dnf install -y"));
        assert!(manual.contains("sqlite-devel"));
        assert!(manual.contains("postgresql"));
    }
}
