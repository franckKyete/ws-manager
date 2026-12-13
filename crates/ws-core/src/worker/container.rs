use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::errors::{Result, WSError};
use crate::models::ContainerConfig;
use crate::worker::ssh::shell_escape;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedToolchain {
    pub kind: &'static str,
    pub primary_image: String,
    pub fallback_image: String,
    pub default_packages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedContainerSpec {
    pub base_image: String,
    pub fallback_base_image: Option<String>,
    pub packages: Vec<String>,
    pub dockerfile_content: String,
    pub fallback_dockerfile_content: Option<String>,
    pub image_hash: String,
    pub image_tag: String,
    pub env: HashMap<String, String>,
    pub mounts: Vec<String>,
    pub workspace_scoped: bool,
    pub source: String,
}

fn run_version_cmd(bin: &str, arg: &str) -> Option<String> {
    Command::new(bin)
        .arg(arg)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

pub fn parse_major_minor(version_output: &str) -> Option<(u32, u32)> {
    for token in version_output.split_whitespace() {
        let cleaned = token.trim_start_matches(['v', 'V', 'g', 'o']);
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

pub fn detect_local_toolchain(repo_dir: Option<&Path>) -> DetectedToolchain {
    let dir = match repo_dir {
        Some(d) if d.is_dir() => d,
        _ => return default_debian_toolchain(),
    };

    if dir.join("Cargo.toml").is_file() {
        let primary = run_version_cmd("rustc", "--version")
            .and_then(|v| parse_major_minor(&v))
            .map(|(maj, min)| format!("rust:{}.{}-slim", maj, min))
            .unwrap_or_else(|| "rust:1-slim".to_string());
        return DetectedToolchain {
            kind: "rust",
            primary_image: primary,
            fallback_image: "rust:1-slim".to_string(),
            default_packages: vec![
                "build-essential".into(),
                "pkg-config".into(),
                "libssl-dev".into(),
                "git".into(),
                "ca-certificates".into(),
            ],
        };
    }

    if dir.join("bun.lock").is_file() || dir.join("bun.lockb").is_file() {
        let primary = run_version_cmd("bun", "--version")
            .and_then(|v| parse_major_minor(&v))
            .map(|(maj, min)| format!("oven/bun:{}.{}-slim", maj, min))
            .unwrap_or_else(|| "oven/bun:1-slim".to_string());
        return DetectedToolchain {
            kind: "bun",
            primary_image: primary,
            fallback_image: "oven/bun:1-slim".to_string(),
            default_packages: vec!["git".into(), "ca-certificates".into()],
        };
    }

    if dir.join("package.json").is_file() {
        let primary = run_version_cmd("node", "-v")
            .and_then(|v| parse_major_minor(&v))
            .map(|(maj, _)| format!("node:{}-slim", maj))
            .unwrap_or_else(|| "node:22-slim".to_string());
        return DetectedToolchain {
            kind: "node",
            primary_image: primary,
            fallback_image: "node:22-slim".to_string(),
            default_packages: vec!["git".into(), "ca-certificates".into()],
        };
    }

    if dir.join("go.mod").is_file() {
        let primary = run_version_cmd("go", "version")
            .and_then(|v| parse_major_minor(&v))
            .map(|(maj, min)| format!("golang:{}.{}-bookworm", maj, min))
            .unwrap_or_else(|| "golang:1-bookworm".to_string());
        return DetectedToolchain {
            kind: "go",
            primary_image: primary,
            fallback_image: "golang:1-bookworm".to_string(),
            default_packages: vec!["git".into(), "ca-certificates".into()],
        };
    }

    if dir.join("pyproject.toml").is_file() || dir.join("requirements.txt").is_file() {
        let primary = run_version_cmd("python3", "--version")
            .and_then(|v| parse_major_minor(&v))
            .map(|(maj, min)| format!("python:{}.{}-slim", maj, min))
            .unwrap_or_else(|| "python:3-slim".to_string());
        return DetectedToolchain {
            kind: "python",
            primary_image: primary,
            fallback_image: "python:3-slim".to_string(),
            default_packages: vec!["git".into(), "ca-certificates".into()],
        };
    }

    default_debian_toolchain()
}

fn default_debian_toolchain() -> DetectedToolchain {
    DetectedToolchain {
        kind: "base",
        primary_image: "debian:bookworm-slim".to_string(),
        fallback_image: "debian:bookworm-slim".to_string(),
        default_packages: vec!["git".into(), "ca-certificates".into(), "curl".into()],
    }
}

fn generate_dockerfile(base_image: &str, packages: &[String]) -> String {
    let mut lines = vec![format!("FROM {}", base_image)];
    if !packages.is_empty() {
        let pkg_list = packages.join(" ");
        let apt_opts = "-o Acquire::http::Pipeline-Depth=0 -o Acquire::ForceIPv4=true -o Acquire::Retries=5 -o Acquire::http::Timeout=30";
        lines.push(format!(
            "RUN if command -v apt-get >/dev/null 2>&1; then \
                 apt-get {apt_opts} update && DEBIAN_FRONTEND=noninteractive apt-get {apt_opts} install -y --no-install-recommends {pkg_list} && rm -rf /var/lib/apt/lists/*; \
             elif command -v apk >/dev/null 2>&1; then \
                 apk add --no-cache {pkg_list}; \
             fi",
            apt_opts = apt_opts,
            pkg_list = pkg_list,
        ));
    }
    lines.push("RUN mkdir -p /tmp/ws-home && chmod 1777 /tmp/ws-home".to_string());
    lines.join("\n") + "\n"
}

pub fn resolve_container_spec(
    project_root: &Path,
    project_cfg: Option<&ContainerConfig>,
    repo_cfg: Option<&ContainerConfig>,
    repo_dir: Option<&Path>,
) -> Result<ResolvedContainerSpec> {
    let effective_cfg = repo_cfg.or(project_cfg);
    let source = if repo_cfg.is_some() {
        "ws-project.yml (repo)".to_string()
    } else if project_cfg.is_some() {
        "ws-project.yml (project)".to_string()
    } else {
        String::new()
    };

    let workspace_scoped = effective_cfg
        .and_then(|c| c.scope.as_deref())
        .is_some_and(|s| s.eq_ignore_ascii_case("workspace"));

    let env = effective_cfg.map(|c| c.env.clone()).unwrap_or_default();
    let mounts = effective_cfg.map(|c| c.mounts.clone()).unwrap_or_default();

    // Case 1: Custom Dockerfile specified in ws-project.yml
    if let Some(df_rel) = effective_cfg.and_then(|c| c.dockerfile.as_deref()) {
        let candidate_repo = repo_dir.map(|d| d.join(df_rel));
        let candidate_proj = project_root.join(df_rel);
        let df_path = if let Some(ref p) = candidate_repo {
            if p.is_file() {
                p.clone()
            } else {
                candidate_proj
            }
        } else {
            candidate_proj
        };
        let dockerfile_content = fs::read_to_string(&df_path).map_err(|e| {
            WSError::Config(format!(
                "Failed to read container dockerfile '{}': {}",
                df_path.display(),
                e
            ))
        })?;
        let hash = short_blake3(&dockerfile_content);
        return Ok(ResolvedContainerSpec {
            base_image: format!("dockerfile:{}", df_rel),
            fallback_base_image: None,
            packages: Vec::new(),
            dockerfile_content,
            fallback_dockerfile_content: None,
            image_tag: format!("ws-env:{}", hash),
            image_hash: hash,
            env,
            mounts,
            workspace_scoped,
            source,
        });
    }

    // Case 2: Explicit image in ws-project.yml
    if let Some(explicit_image) = effective_cfg.and_then(|c| c.image.as_deref()) {
        let packages = effective_cfg
            .map(|c| c.packages.clone())
            .unwrap_or_default();
        let dockerfile_content = generate_dockerfile(explicit_image, &packages);
        let hash = short_blake3(&dockerfile_content);
        return Ok(ResolvedContainerSpec {
            base_image: explicit_image.to_string(),
            fallback_base_image: None,
            packages,
            dockerfile_content,
            fallback_dockerfile_content: None,
            image_tag: format!("ws-env:{}", hash),
            image_hash: hash,
            env,
            mounts,
            workspace_scoped,
            source,
        });
    }

    // Case 3: Zero-config auto-mirror of local toolchain (+ optional extra packages from ws-project.yml)
    let detected = detect_local_toolchain(repo_dir);
    let mut packages = detected.default_packages.clone();
    if let Some(cfg) = effective_cfg {
        for pkg in &cfg.packages {
            if !packages.contains(pkg) {
                packages.push(pkg.clone());
            }
        }
    }
    let dockerfile_content = generate_dockerfile(&detected.primary_image, &packages);
    let fallback_dockerfile_content = if detected.primary_image != detected.fallback_image {
        Some(generate_dockerfile(&detected.fallback_image, &packages))
    } else {
        None
    };
    let hash = short_blake3(&dockerfile_content);
    let final_source = if source.is_empty() {
        format!("auto-mirror ({})", detected.kind)
    } else {
        format!("{} + auto-mirror ({})", source, detected.kind)
    };

    Ok(ResolvedContainerSpec {
        base_image: detected.primary_image,
        fallback_base_image: if fallback_dockerfile_content.is_some() {
            Some(detected.fallback_image)
        } else {
            None
        },
        packages,
        dockerfile_content,
        fallback_dockerfile_content,
        image_tag: format!("ws-env:{}", hash),
        image_hash: hash,
        env,
        mounts,
        workspace_scoped,
        source: final_source,
    })
}

fn short_blake3(input: &str) -> String {
    let hex = blake3::hash(input.as_bytes()).to_hex().to_string();
    hex[..12].to_string()
}

pub fn sanitize_container_slug(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    cleaned.trim_matches('-').to_string()
}

pub fn container_name(project_name: &str, ws_name: &str, repo_name: Option<&str>) -> String {
    let p = sanitize_container_slug(project_name);
    let w = sanitize_container_slug(ws_name);
    match repo_name {
        Some(r) => format!("ws-{}-{}-{}", p, w, sanitize_container_slug(r)),
        None => format!("ws-{}-{}", p, w),
    }
}

/// Build a shell script that ensures `spec.image_tag` exists on the worker (building from
/// inline Dockerfile if missing, with automatic fallback tag on registry pull failure).
pub fn build_image_ensure_script(runtime: &str, spec: &ResolvedContainerSpec) -> String {
    let rt = shell_escape(runtime);
    let tag = shell_escape(&spec.image_tag);
    let primary_b64 = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        spec.dockerfile_content.as_bytes(),
    );

    if let Some(ref fb_df) = spec.fallback_dockerfile_content {
        let fb_b64 = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            fb_df.as_bytes(),
        );
        let fb_img = spec.fallback_base_image.as_deref().unwrap_or("fallback");
        format!(
            "if ! {rt} image inspect {tag} >/dev/null 2>&1; then \
               printf '%s' {primary_b64} | base64 -d | {rt} build -t {tag} - || {{ \
                 echo 'Note: primary base image unavailable, falling back to {fb_img}...'; \
                 printf '%s' {fb_b64} | base64 -d | {rt} build -t {tag} -; \
               }}; \
             fi",
            rt = rt,
            tag = tag,
            primary_b64 = shell_escape(&primary_b64),
            fb_b64 = shell_escape(&fb_b64),
            fb_img = fb_img,
        )
    } else {
        format!(
            "if ! {rt} image inspect {tag} >/dev/null 2>&1; then \
               printf '%s' {primary_b64} | base64 -d | {rt} build -t {tag} -; \
             fi",
            rt = rt,
            tag = tag,
            primary_b64 = shell_escape(&primary_b64),
        )
    }
}

/// Build a shell command that checks if a warm container is running with matching image hash.
/// Exits 0 if ready, non-zero if it needs to be started/recreated.
pub fn build_container_check_cmd(runtime: &str, cname: &str, expected_hash: &str) -> String {
    format!(
        "RUNNING=$({rt} inspect -f '{{{{.State.Running}}}}' {cname} 2>/dev/null || true); \
         HASH=$({rt} inspect -f '{{{{index .Config.Labels \"ws.image_hash\"}}}}' {cname} 2>/dev/null || true); \
         [ \"$RUNNING\" = \"true\" ] && [ \"$HASH\" = {hash} ]",
        rt = shell_escape(runtime),
        cname = shell_escape(cname),
        hash = shell_escape(expected_hash),
    )
}

/// Build a shell script that builds the image (if missing) and starts the warm container.
pub fn build_container_start_script(
    runtime: &str,
    worker_os: &str,
    cname: &str,
    project_name: &str,
    ws_name: &str,
    repo_label: &str,
    remote_project_dir: &str,
    remote_root_expanded_expr: &str,
    spec: &ResolvedContainerSpec,
) -> String {
    let rt = shell_escape(runtime);
    let image_script = build_image_ensure_script(runtime, spec);
    let is_podman = runtime.ends_with("podman");

    let mut run_args = vec![
        rt.clone(),
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        shell_escape(cname),
        "--label".to_string(),
        "ws.managed=true".to_string(),
        "--label".to_string(),
        shell_escape(&format!("ws.project={}", project_name)),
        "--label".to_string(),
        shell_escape(&format!("ws.workspace={}", ws_name)),
        "--label".to_string(),
        shell_escape(&format!("ws.repo={}", repo_label)),
        "--label".to_string(),
        shell_escape(&format!("ws.image_hash={}", spec.image_hash)),
    ];

    if worker_os == "linux" {
        run_args.push("--network".to_string());
        run_args.push("host".to_string());
    }

    if is_podman {
        run_args.push("--userns=keep-id".to_string());
    } else {
        run_args.push("--user".to_string());
        run_args.push("\"$(id -u):$(id -g)\"".to_string());
        run_args.push("-e".to_string());
        run_args.push("HOME=/tmp/ws-home".to_string());
    }

    // Same-path project bind mount so git worktree pointers (.git -> bares/*.git/worktrees/...) work
    run_args.push("-v".to_string());
    run_args.push(shell_escape(&format!(
        "{}:{}",
        remote_project_dir, remote_project_dir
    )));

    // Shared persistent dependency caches under <remote_root>/.ws-caches
    let caches = [
        ("cargo", "/ws-cache/cargo", "CARGO_HOME=/ws-cache/cargo"),
        ("bun", "/ws-cache/bun", "BUN_INSTALL_CACHE_DIR=/ws-cache/bun"),
        ("npm", "/ws-cache/npm", "npm_config_cache=/ws-cache/npm"),
        ("pip", "/ws-cache/pip", "PIP_CACHE_DIR=/ws-cache/pip"),
        ("go", "/ws-cache/go", "GOMODCACHE=/ws-cache/go/pkg/mod"),
    ];
    for (sub, mount_dest, env_kv) in caches {
        run_args.push("-v".to_string());
        run_args.push(format!(
            "\"$WS_CACHE_ROOT/{}:{}\"",
            sub, mount_dest
        ));
        run_args.push("-e".to_string());
        run_args.push(shell_escape(env_kv));
    }
    run_args.push("-e".to_string());
    run_args.push("GOCACHE=/ws-cache/go/build".to_string());

    for (k, v) in &spec.env {
        run_args.push("-e".to_string());
        run_args.push(shell_escape(&format!("{}={}", k, v)));
    }
    for m in &spec.mounts {
        run_args.push("-v".to_string());
        run_args.push(shell_escape(m));
    }

    run_args.push(shell_escape(&spec.image_tag));
    run_args.push("sleep".to_string());
    run_args.push("infinity".to_string());

    format!(
        "set -e; \
         {image_script}; \
         WS_CACHE_ROOT={cache_root}; \
         mkdir -p \"$WS_CACHE_ROOT/cargo\" \"$WS_CACHE_ROOT/bun\" \"$WS_CACHE_ROOT/npm\" \"$WS_CACHE_ROOT/pip\" \"$WS_CACHE_ROOT/go\"; \
         {rt} rm -f {cname} >/dev/null 2>&1 || true; \
         {run_cmd} >/dev/null",
        image_script = image_script,
        cache_root = remote_root_expanded_expr,
        rt = rt,
        cname = shell_escape(cname),
        run_cmd = run_args.join(" "),
    )
}

pub fn build_container_exec_cmd(
    runtime: &str,
    cname: &str,
    workdir: &str,
    env_vars: &HashMap<String, String>,
    command_str: &str,
    interactive_tty: bool,
) -> String {
    let mut parts = vec![shell_escape(runtime), "exec".to_string()];
    if interactive_tty {
        parts.push("-it".to_string());
    }
    parts.push("-w".to_string());
    parts.push(shell_escape(workdir));
    for (k, v) in env_vars {
        parts.push("-e".to_string());
        parts.push(shell_escape(&format!("{}={}", k, v)));
    }
    parts.push(shell_escape(cname));
    parts.push("sh".to_string());
    parts.push("-c".to_string());
    parts.push(shell_escape(command_str));
    parts.join(" ")
}

pub fn build_container_cleanup_cmd(runtime: &str, project_name: &str, ws_name: &str) -> String {
    let rt = shell_escape(runtime);
    format!(
        "IDS=$({rt} ps -aq --filter {pf} --filter {wf} 2>/dev/null || true); \
         if [ -n \"$IDS\" ]; then {rt} rm -f $IDS >/dev/null 2>&1 || true; fi",
        rt = rt,
        pf = shell_escape(&format!("label=ws.project={}", project_name)),
        wf = shell_escape(&format!("label=ws.workspace={}", ws_name)),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSizeEstimate {
    Cached { bytes: u64 },
    BaseCached { base_bytes: u64, pkg_est_mb: u64 },
    RegistryDownload { compressed_bytes: u64, pkg_est_mb: u64 },
    Heuristic { est_mb: u64 },
}

impl ImageSizeEstimate {
    pub fn display(&self) -> String {
        match self {
            Self::Cached { bytes } => format!("cached ({:.0} MB)", *bytes as f64 / 1_048_576.0),
            Self::BaseCached { pkg_est_mb, .. } => {
                if *pkg_est_mb == 0 {
                    "base cached (0 MB dl)".to_string()
                } else {
                    format!("base cached + ~{} MB pkgs", pkg_est_mb)
                }
            }
            Self::RegistryDownload {
                compressed_bytes,
                pkg_est_mb,
            } => {
                let dl_mb = (*compressed_bytes as f64 / 1_048_576.0).round() as u64;
                if *pkg_est_mb == 0 {
                    format!("~{} MB dl", dl_mb)
                } else {
                    format!("~{} MB dl + ~{} MB pkgs", dl_mb, pkg_est_mb)
                }
            }
            Self::Heuristic { est_mb } => format!("~{} MB (est.)", est_mb),
        }
    }

    pub fn estimated_download_mb(&self) -> u64 {
        match self {
            Self::Cached { .. } => 0,
            Self::BaseCached { pkg_est_mb, .. } => *pkg_est_mb,
            Self::RegistryDownload {
                compressed_bytes,
                pkg_est_mb,
            } => ((*compressed_bytes as f64 / 1_048_576.0).round() as u64) + *pkg_est_mb,
            Self::Heuristic { est_mb } => *est_mb,
        }
    }
}

pub fn estimate_packages_mb(packages: &[String]) -> u64 {
    let mut mb = 0u64;
    for pkg in packages {
        match pkg.as_str() {
            "build-essential" => mb += 95,
            "libssl-dev" => mb += 12,
            "git" => mb += 18,
            _ => mb += 6,
        }
    }
    mb
}

pub fn estimate_base_image_mb(base_image: &str) -> u64 {
    let lower = base_image.to_ascii_lowercase();
    if lower.contains("alpine") {
        15
    } else if lower.starts_with("rust:") {
        if lower.contains("slim") { 260 } else { 480 }
    } else if lower.starts_with("oven/bun:") {
        if lower.contains("slim") { 45 } else { 90 }
    } else if lower.starts_with("node:") {
        if lower.contains("slim") { 75 } else { 360 }
    } else if lower.starts_with("golang:") {
        if lower.contains("alpine") { 95 } else { 300 }
    } else if lower.starts_with("python:") {
        if lower.contains("slim") { 50 } else { 350 }
    } else if lower.starts_with("debian:") {
        if lower.contains("slim") { 30 } else { 55 }
    } else if lower.starts_with("ubuntu:") {
        35
    } else {
        120
    }
}

pub fn rust_arch_to_oci(arch: &str) -> &'static str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "arm" => "arm",
        _ => "amd64",
    }
}

/// Parse a `docker/podman manifest inspect` JSON output.
/// Returns `Ok(Some(bytes))` if layer sizes were directly present, or `Ok(None)` if it is a
/// manifest index/list (returning the matching platform digest in the second tuple element).
pub fn parse_manifest_size_or_digest(
    json_str: &str,
    oci_arch: &str,
) -> (Option<u64>, Option<String>) {
    let val: serde_json::Value = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(_) => return (None, None),
    };

    if let Some(layers) = val.get("layers").and_then(|l| l.as_array()) {
        let sum: u64 = layers
            .iter()
            .filter_map(|l| l.get("size").and_then(|s| s.as_u64()))
            .sum();
        if sum > 0 {
            return (Some(sum), None);
        }
    }

    if let Some(manifests) = val.get("manifests").and_then(|m| m.as_array()) {
        for m in manifests {
            let os = m
                .pointer("/platform/os")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let arch = m
                .pointer("/platform/architecture")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if os == "linux" && arch == oci_arch {
                if let Some(digest) = m.get("digest").and_then(|d| d.as_str()) {
                    return (None, Some(digest.to_string()));
                }
            }
        }
    }

    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_parse_major_minor() {
        assert_eq!(
            parse_major_minor("rustc 1.97.1 (8bab26f4f 2026-07-14)"),
            Some((1, 97))
        );
        assert_eq!(parse_major_minor("v22.14.0"), Some((22, 14)));
        assert_eq!(parse_major_minor("1.2.4"), Some((1, 2)));
        assert_eq!(parse_major_minor("go version go1.24.1 linux/amd64"), Some((1, 24)));
        assert_eq!(parse_major_minor("Python 3.13.2"), Some((3, 13)));
    }

    #[test]
    fn test_detect_local_toolchain_manifests() {
        let rust_dir = TempDir::new().unwrap();
        fs::write(rust_dir.path().join("Cargo.toml"), "[package]\nname='a'\n").unwrap();
        assert_eq!(detect_local_toolchain(Some(rust_dir.path())).kind, "rust");

        let bun_dir = TempDir::new().unwrap();
        fs::write(bun_dir.path().join("bun.lock"), "").unwrap();
        fs::write(bun_dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(detect_local_toolchain(Some(bun_dir.path())).kind, "bun");

        let node_dir = TempDir::new().unwrap();
        fs::write(node_dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(detect_local_toolchain(Some(node_dir.path())).kind, "node");

        let go_dir = TempDir::new().unwrap();
        fs::write(go_dir.path().join("go.mod"), "module example.com/a\n").unwrap();
        assert_eq!(detect_local_toolchain(Some(go_dir.path())).kind, "go");

        let py_dir = TempDir::new().unwrap();
        fs::write(py_dir.path().join("pyproject.toml"), "").unwrap();
        assert_eq!(detect_local_toolchain(Some(py_dir.path())).kind, "python");

        let empty_dir = TempDir::new().unwrap();
        assert_eq!(detect_local_toolchain(Some(empty_dir.path())).kind, "base");
    }

    #[test]
    fn test_resolve_container_spec_override_and_hash_stability() {
        let dir = TempDir::new().unwrap();
        let proj_cfg = ContainerConfig {
            image: Some("rust:1.85-slim".to_string()),
            packages: vec!["pkg-config".to_string()],
            ..Default::default()
        };
        let repo_cfg = ContainerConfig {
            image: Some("oven/bun:1.2-slim".to_string()),
            packages: vec!["git".to_string()],
            ..Default::default()
        };

        let s1 = resolve_container_spec(dir.path(), Some(&proj_cfg), Some(&repo_cfg), None).unwrap();
        assert_eq!(s1.base_image, "oven/bun:1.2-slim");
        assert!(s1.image_tag.starts_with("ws-env:"));

        let mut repo_cfg2 = repo_cfg.clone();
        repo_cfg2.packages.push("curl".to_string());
        let s2 =
            resolve_container_spec(dir.path(), Some(&proj_cfg), Some(&repo_cfg2), None).unwrap();
        assert_ne!(s1.image_hash, s2.image_hash);
    }

    #[test]
    fn test_docker_vs_podman_start_script() {
        let dir = TempDir::new().unwrap();
        let cfg = ContainerConfig {
            image: Some("rust:1.85-slim".to_string()),
            ..Default::default()
        };
        let spec = resolve_container_spec(dir.path(), Some(&cfg), None, None).unwrap();

        let docker_script = build_container_start_script(
            "docker",
            "linux",
            "ws-proj-feat-app",
            "proj",
            "feat",
            "app",
            "/home/u/ws-workers/proj",
            "/home/u/ws-workers/.ws-caches",
            &spec,
        );
        assert!(docker_script.contains("--network host"));
        assert!(docker_script.contains("--user \"$(id -u):$(id -g)\""));
        assert!(docker_script.contains("CARGO_HOME=/ws-cache/cargo"));

        let podman_script = build_container_start_script(
            "podman",
            "linux",
            "ws-proj-feat-app",
            "proj",
            "feat",
            "app",
            "/home/u/ws-workers/proj",
            "/home/u/ws-workers/.ws-caches",
            &spec,
        );
        assert!(podman_script.contains("--userns=keep-id"));
        assert!(!podman_script.contains("--user \"$(id -u):$(id -g)\""));
    }

    #[test]
    fn test_parse_manifest_size_and_list() {
        let single = r#"{"layers":[{"size":10485760},{"size":20971520}]}"#;
        let (size, digest) = parse_manifest_size_or_digest(single, "amd64");
        assert_eq!(size, Some(31_457_280));
        assert!(digest.is_none());

        let index = r#"{"manifests":[{"digest":"sha256:aaa","platform":{"os":"linux","architecture":"arm64"}},{"digest":"sha256:bbb","platform":{"os":"linux","architecture":"amd64"}}]}"#;
        let (size2, digest2) = parse_manifest_size_or_digest(index, "amd64");
        assert!(size2.is_none());
        assert_eq!(digest2.as_deref(), Some("sha256:bbb"));
    }
}
