//! Adapter that lets the daemon loop drive the supervisor.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use ws_core::plugin::PluginRuntime;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::api::{CoreApi, Roots};

use crate::launch::{self, LaunchContext};
use crate::registry::Registry;
use crate::supervisor::{Supervisor, SupervisorConfig};
use crate::watch::Watcher;

const ROOTS_REFRESH: Duration = Duration::from_secs(30);

fn core_api(cfg: &SupervisorConfig, roots: &Roots) -> CoreApi {
    CoreApi {
        dirs: cfg.dirs.clone(),
        roots: Arc::clone(roots),
        status: Arc::clone(&cfg.status),
        log: Arc::clone(&cfg.log),
        ws: cfg.ws.clone(),
        owned: Default::default(),
        runtime_dir: cfg.runtime_dir.clone(),
    }
}

/// Run a plugin's CLI command in this process, with or without a daemon around, and
/// return its exit code.
pub fn run_plugin_command(
    cfg: SupervisorConfig,
    project_roots: Roots,
    command: &str,
    args: &[String],
    cwd: &Path,
) -> Result<i32, String> {
    let reserved: Vec<&str> = cfg.reserved.iter().map(String::as_str).collect();
    let registry = Registry::discover(&cfg.dirs.manifests(), &reserved)
        .map_err(|e| format!("manifests: {e}"))?;
    let manifest = registry
        .plugins
        .values()
        .find(|m| m.commands.iter().any(|c| c.name == command))
        .ok_or_else(|| format!("no plugin provides '{command}'"))?;
    let api = core_api(&cfg, &project_roots);
    let ctx = LaunchContext {
        dirs: cfg.dirs.clone(),
        project_roots: project_roots(),
        runtime_dir: cfg.runtime_dir.clone(),
    };
    launch::run_command(&ctx, manifest, command, args, cwd, &api)
}

pub struct HostRuntime {
    sup: Supervisor,
    /// Polls on its own thread, so nothing it reads can stall the daemon loop.
    watcher: Option<Watcher>,
    stop: Arc<AtomicBool>,
    /// The manifest directory and the grants file: both are replaced atomically on change.
    watched: [PathBuf; 2],
    stamps: [Option<SystemTime>; 2],
    project_roots: Roots,
    last_roots: Instant,
}

impl HostRuntime {
    /// Serves the core API to the plugins and feeds them events.
    pub fn new(mut cfg: SupervisorConfig, project_roots: Roots) -> Self {
        cfg.handler = Arc::new(core_api(&cfg, &project_roots));
        let watcher = Watcher::new(Arc::clone(&cfg.broker), Arc::clone(&project_roots));
        let watched = [cfg.dirs.manifests(), cfg.dirs.grants_file()];
        Self {
            sup: Supervisor::new(cfg),
            watcher: Some(watcher),
            stop: Arc::default(),
            watched,
            stamps: [None; 2],
            project_roots,
            last_roots: Instant::now(),
        }
    }

    fn stamps(&self) -> [Option<SystemTime>; 2] {
        self.watched
            .each_ref()
            .map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
    }
}

impl PluginRuntime for HostRuntime {
    fn start(&mut self) {
        self.sup
            .set_project_roots((self.project_roots)(), Instant::now());
        self.stamps = self.stamps();
        self.sup.start_all(Instant::now());
        if let Some(mut watcher) = self.watcher.take() {
            let stop = Arc::clone(&self.stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    watcher.tick(Instant::now());
                    std::thread::sleep(Duration::from_millis(250));
                }
            });
        }
    }

    fn tick(&mut self) {
        let now = Instant::now();
        // `ws plugin install/grant/revoke` edit these: pick it up within a tick.
        let stamps = self.stamps();
        if stamps != self.stamps {
            self.stamps = stamps;
            self.sup.refresh(now);
        }
        if now.duration_since(self.last_roots) >= ROOTS_REFRESH {
            self.last_roots = now;
            self.sup.set_project_roots((self.project_roots)(), now);
        }
        self.sup.tick(now);
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.sup.shutdown();
    }
}
