//! Adapter that lets the daemon loop drive the supervisor.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use ws_core::plugin::PluginRuntime;

use crate::supervisor::{Supervisor, SupervisorConfig};

const ROOTS_REFRESH: Duration = Duration::from_secs(30);

pub struct HostRuntime {
    sup: Supervisor,
    /// The manifest directory and the grants file: both are replaced atomically on change.
    watched: [PathBuf; 2],
    stamps: [Option<SystemTime>; 2],
    project_roots: Box<dyn Fn() -> Vec<PathBuf>>,
    last_roots: Instant,
}

impl HostRuntime {
    pub fn new(cfg: SupervisorConfig, project_roots: Box<dyn Fn() -> Vec<PathBuf>>) -> Self {
        let watched = [cfg.dirs.manifests(), cfg.dirs.grants_file()];
        Self {
            sup: Supervisor::new(cfg),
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
        self.sup.shutdown();
    }
}
