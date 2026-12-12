//! Turn a manifest plus the user's grants into a sandbox [`Policy`]. Pure and testable:
//! nothing here touches the kernel.

use std::path::{Path, PathBuf};

use thiserror::Error;
use ws_plugin_api::permission::PROJECT_ROOTS;
use ws_plugin_api::{Manifest, Permission};

use crate::paths::PluginDirs;

/// Host maximums; a manifest may lower a limit but never raise it above these.
pub const MAX_ADDRESS_SPACE_MB: u64 = 16 * 1024;
pub const MAX_NPROC: u64 = 512;
pub const MAX_NOFILE: u64 = 4096;
pub const MAX_CPU_SECONDS: u64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedLimits {
    pub address_space_bytes: u64,
    pub nproc: u64,
    pub nofile: u64,
    pub cpu_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub read_only: Vec<PathBuf>,
    pub read_exec: Vec<PathBuf>,
    pub read_write: Vec<PathBuf>,
    /// Outbound TCP ports (`net:port:<n>`); empty means no network at all.
    pub net_ports: Vec<u16>,
    pub limits: ResolvedLimits,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PolicyError {
    #[error("'{grant}' would expose protected path '{protected}'")]
    Protected { grant: String, protected: String },
    #[error("'{grant}' leads through a symlink out of the writable grant around it")]
    Escapes { grant: String },
    #[error("${{PROJECT_ROOTS}} used but no project roots are registered")]
    NoProjectRoots,
}

pub struct PolicyContext {
    pub dirs: PluginDirs,
    pub project_roots: Vec<PathBuf>,
    /// `$XDG_RUNTIME_DIR`: ssh-agent, D-Bus and display sockets live here.
    pub runtime_dir: Option<PathBuf>,
}

fn expand(p: &str, roots: &[PathBuf]) -> Result<Vec<PathBuf>, PolicyError> {
    match p.strip_prefix(PROJECT_ROOTS) {
        None => Ok(vec![PathBuf::from(p)]),
        Some(_) if roots.is_empty() => Err(PolicyError::NoProjectRoots),
        Some(rest) => Ok(roots
            .iter()
            .map(|r| r.join(rest.trim_start_matches('/')))
            .collect()),
    }
}

impl PolicyContext {
    fn protected(&self) -> Vec<PathBuf> {
        let runtime = self
            .runtime_dir
            .clone()
            .unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::getuid() }).into());
        [
            self.dirs.config.clone(),
            self.dirs.data.join("plugins"),
            "/run/docker.sock".into(),
            "/var/run/docker.sock".into(),
            runtime,
        ]
        .into_iter()
        .map(|p| canon(&p))
        .collect()
    }
}

/// Resolve symlinks where the path exists, so `..`/symlink tricks cannot dodge the checks.
fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn limit(over: Option<u64>, default: u64, max: u64) -> u64 {
    over.unwrap_or(default).min(max)
}

impl Policy {
    /// The fixed baseline every plugin gets; the manifest cannot widen it.
    pub fn baseline(install_dir: &Path, data_dir: &Path) -> Self {
        let p = |s: &str| PathBuf::from(s);
        Self {
            read_exec: vec![
                install_dir.into(),
                p("/usr"),
                p("/lib"),
                p("/lib64"),
                p("/bin"),
            ],
            read_only: vec![
                p("/etc/ld.so.cache"),
                p("/proc"),
                p("/dev/urandom"),
                p("/dev/zero"),
            ],
            read_write: vec![data_dir.into(), p("/tmp"), p("/dev/null")],
            net_ports: vec![],
            limits: ResolvedLimits {
                address_space_bytes: 8 * 1024 * 1024 * 1024,
                nproc: 128,
                nofile: 512,
                cpu_seconds: None,
            },
        }
    }

    /// Build the policy from the permissions the user actually granted.
    /// `ws.*` permissions are API-level and do not affect the sandbox.
    pub fn for_plugin(
        m: &Manifest,
        granted: &[Permission],
        ctx: &PluginContextRef,
    ) -> Result<Self, PolicyError> {
        let install = Path::new(&m.entry).parent().unwrap_or(Path::new("/"));
        let mut policy = Self::baseline(install, &ctx.dirs.plugin_data(&m.id));
        let own_data = canon(&ctx.dirs.plugin_data(&m.id));
        let protected = ctx.protected();
        let check = |label: &str, path: &Path| -> Result<PathBuf, PolicyError> {
            let path = canon(path);
            match protected.iter().find(|q| {
                (path.starts_with(q) || q.starts_with(&path)) && !path.starts_with(&own_data)
            }) {
                Some(q) => Err(PolicyError::Protected {
                    grant: label.to_string(),
                    protected: q.display().to_string(),
                }),
                None => Ok(path),
            }
        };
        check("entry (install directory)", install)?;
        // The writable paths as granted, before symlinks are resolved.
        let mut writable = vec![];
        for g in granted {
            if let Permission::FsWrite(s) = g {
                writable.extend(expand(s, &ctx.project_roots)?);
            }
        }
        for g in granted {
            match g {
                Permission::FsRead(s) | Permission::FsWrite(s) => {
                    for literal in expand(s, &ctx.project_roots)? {
                        let path = check(&g.to_string(), &literal)?;
                        // A plugin that can write above this path can redirect it.
                        if writable.iter().any(|w| {
                            *w != literal && literal.starts_with(w) && !path.starts_with(canon(w))
                        }) {
                            return Err(PolicyError::Escapes {
                                grant: g.to_string(),
                            });
                        }
                        if matches!(g, Permission::FsRead(_)) {
                            policy.read_only.push(path);
                        } else {
                            policy.read_write.push(path);
                        }
                    }
                }
                Permission::Exec(bin) => policy
                    .read_exec
                    .push(check(&g.to_string(), Path::new(bin))?),
                Permission::NetPort(n) => policy.net_ports.push(*n),
                _ => {}
            }
        }
        let l = &m.limits;
        policy.limits = ResolvedLimits {
            address_space_bytes: limit(l.address_space_mb, 8 * 1024, MAX_ADDRESS_SPACE_MB) << 20,
            nproc: limit(l.nproc, 128, MAX_NPROC),
            nofile: limit(l.nofile, 512, MAX_NOFILE),
            cpu_seconds: l.cpu_seconds.map(|c| c.min(MAX_CPU_SECONDS)),
        };
        Ok(policy)
    }
}

pub type PluginContextRef = PolicyContext;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn manifest(limits: serde_json::Value) -> Manifest {
        Manifest::from_json(
            &json!({
                "id": "probe", "name": "Probe", "version": "1", "protocol": 1,
                "entry": "/opt/probe/bin/probe", "entry_sha256": "a".repeat(64),
                "limits": limits
            })
            .to_string(),
        )
        .unwrap()
    }

    fn ctx() -> PolicyContext {
        PolicyContext {
            dirs: PluginDirs::new("/home/u/.config/ws", "/home/u/.local/share/ws"),
            project_roots: vec!["/home/u/projects".into(), "/srv/work".into()],
            runtime_dir: Some("/run/user/1000".into()),
        }
    }

    fn p(s: &str) -> Permission {
        s.parse().unwrap()
    }

    #[test]
    fn grants_map_to_paths_ports_and_exec_and_expand_project_roots() {
        let granted = [
            p("ws.workspaces.read"),
            p("fs.read:${PROJECT_ROOTS}"),
            p("fs.write:${PROJECT_ROOTS}/build"),
            p("net:port:443"),
            p("exec:/usr/bin/git"),
        ];
        let pol = Policy::for_plugin(&manifest(json!({})), &granted, &ctx()).unwrap();
        assert!(pol.read_only.contains(&"/srv/work".into()));
        assert!(pol.read_write.contains(&"/home/u/projects/build".into()));
        assert_eq!(pol.net_ports, [443]);
        assert!(pol.read_exec.contains(&"/usr/bin/git".into()));
        assert!(
            pol.read_exec.contains(&"/opt/probe/bin".into()),
            "install dir"
        );
        assert!(pol
            .read_write
            .contains(&"/home/u/.local/share/ws/plugins/probe".into()));
    }

    #[test]
    fn a_grant_redirected_out_of_the_writable_one_around_it_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = canon(tmp.path()).join("project");
        let outside = canon(tmp.path()).join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("docs")).unwrap();
        let mut ctx = ctx();
        ctx.project_roots = vec![root];
        let granted = [
            p("fs.write:${PROJECT_ROOTS}"),
            p("fs.read:${PROJECT_ROOTS}/docs"),
        ];
        assert!(matches!(
            Policy::for_plugin(&manifest(json!({})), &granted, &ctx),
            Err(PolicyError::Escapes { .. })
        ));
    }

    #[test]
    fn no_grants_means_baseline_only_and_no_network() {
        let pol = Policy::for_plugin(&manifest(json!({})), &[], &ctx()).unwrap();
        assert!(pol.net_ports.is_empty());
        assert_eq!(pol.read_write.len(), 3); // data dir, /tmp, /dev/null
    }

    #[test]
    fn grants_that_reach_protected_paths_are_refused() {
        for bad in [
            "fs.read:/home/u",
            "fs.read:/home/u/.config/ws",
            "fs.write:/home/u/.config/ws/plugins",
            "fs.read:/home/u/.local/share/ws/plugins/other",
            "fs.read:/run/user/1000/bus",
            "fs.read:/run",
            "fs.read:/var/run/docker.sock",
        ] {
            assert!(
                matches!(
                    Policy::for_plugin(&manifest(json!({})), &[p(bad)], &ctx()),
                    Err(PolicyError::Protected { .. })
                ),
                "{bad}"
            );
        }
        // its own data dir is always fine
        assert!(Policy::for_plugin(
            &manifest(json!({})),
            &[p("fs.read:/home/u/.local/share/ws/plugins/probe")],
            &ctx()
        )
        .is_ok());
    }

    #[test]
    fn an_install_dir_that_contains_protected_paths_is_refused() {
        let mut m = manifest(json!({}));
        m.entry = "/home/u/probe".into();
        assert!(matches!(
            Policy::for_plugin(&m, &[], &ctx()),
            Err(PolicyError::Protected { .. })
        ));
    }

    #[test]
    fn symlinks_cannot_dodge_the_protected_path_check() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let link = tmp.path().join("innocent");
        std::os::unix::fs::symlink(&cfg, &link).unwrap();
        let c = PolicyContext {
            dirs: PluginDirs::new(&cfg, tmp.path().join("data")),
            project_roots: vec![],
            runtime_dir: None,
        };
        let grant = p(&format!("fs.read:{}", link.display()));
        assert!(matches!(
            Policy::for_plugin(&manifest(json!({})), &[grant], &c),
            Err(PolicyError::Protected { .. })
        ));
    }

    #[test]
    fn project_roots_grant_needs_registered_roots() {
        let mut c = ctx();
        c.project_roots.clear();
        assert_eq!(
            Policy::for_plugin(&manifest(json!({})), &[p("fs.read:${PROJECT_ROOTS}")], &c),
            Err(PolicyError::NoProjectRoots)
        );
    }

    #[test]
    fn limits_are_capped_at_host_maximums() {
        let m = manifest(
            json!({"nofile": 1000000, "nproc": 4, "cpu_seconds": 999999999, "address_space_mb": 64}),
        );
        let l = Policy::for_plugin(&m, &[], &ctx()).unwrap().limits;
        assert_eq!(
            (l.nofile, l.nproc, l.cpu_seconds),
            (MAX_NOFILE, 4, Some(MAX_CPU_SECONDS))
        );
        assert_eq!(l.address_space_bytes, 64 << 20);
    }
}
