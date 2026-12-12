//! Turns state on disk and in session daemons into events. Polls only what somebody has
//! subscribed to, so with no subscribers it does nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use ws_plugin_api::session::{SessionClient, SessionRequest, SessionResponse};

use crate::api::{config_file, manager, session_socket, workspaces, Roots};
use crate::events::Broker;

const POLL: Duration = Duration::from_secs(2);
const TICK: Duration = Duration::from_secs(5);
/// A stuck session daemon must not delay everybody else's events for long.
const SESSION_TIMEOUT: Duration = Duration::from_millis(200);
/// A session socket may be a plugin's own: bound what is remembered from it.
const MAX_SERVICES: usize = 64;
const MAX_NAME: usize = 128;

/// (project, workspace, service)
type ServiceKey = (PathBuf, String, String);

pub struct Watcher {
    broker: Arc<Broker>,
    roots: Roots,
    last_poll: Option<Instant>,
    last_tick: Option<Instant>,
    /// `None` until first observed: the first look only records what already exists.
    workspaces: BTreeMap<PathBuf, BTreeSet<String>>,
    configs: BTreeMap<PathBuf, Option<SystemTime>>,
    /// `None` until first observed.
    services: Option<BTreeMap<ServiceKey, (String, u64)>>,
}

impl Watcher {
    pub fn new(broker: Arc<Broker>, roots: Roots) -> Self {
        Self {
            broker,
            roots,
            last_poll: None,
            last_tick: None,
            workspaces: BTreeMap::new(),
            configs: BTreeMap::new(),
            services: None,
        }
    }

    pub fn tick(&mut self, now: Instant) {
        let due =
            |last: Option<Instant>, every| last.is_none_or(|t| now.duration_since(t) >= every);
        if due(self.last_tick, TICK) && self.broker.wants("tick") {
            self.last_tick = Some(now);
            self.broker.publish("tick", json!({}), Some("tick"));
        }
        if due(self.last_poll, POLL) {
            self.last_poll = Some(now);
            self.poll();
        }
    }

    pub fn poll(&mut self) {
        let wants_workspaces = ["workspace.created", "workspace.ended"]
            .iter()
            .any(|e| self.broker.wants(e));
        let configs = self.broker.wants("config.changed");
        let services = self.broker.wants("process.state") || self.broker.wants("output.available");
        // Forget what nobody watches, so a later subscriber starts from a fresh look.
        if !wants_workspaces {
            self.workspaces.clear();
        }
        if !configs {
            self.configs.clear();
        }
        if !services {
            self.services = None;
        }
        if !(wants_workspaces || configs || services) {
            return;
        }
        let mut seen = BTreeMap::new();
        for root in (self.roots)() {
            if configs {
                self.poll_config(&root);
            }
            if !(wants_workspaces || services) {
                continue;
            }
            let Ok(m) = manager(&root) else { continue };
            let names: BTreeSet<String> = workspaces(&m).into_keys().collect();
            if services {
                for name in &names {
                    self.read_services(&root, name, session_socket(&m, name), &mut seen);
                }
            }
            if wants_workspaces {
                if let Some(before) = self.workspaces.get(&root) {
                    for (event, list) in [
                        ("workspace.created", names.difference(before)),
                        ("workspace.ended", before.difference(&names)),
                    ] {
                        for name in list {
                            let params = json!({"project": root, "workspace": name});
                            self.broker.publish(event, params, None);
                        }
                    }
                }
                self.workspaces.insert(root, names);
            }
        }
        if services {
            self.publish_services(seen);
        }
    }

    fn poll_config(&mut self, root: &std::path::Path) {
        let stamp = config_file(root)
            .and_then(|f| std::fs::metadata(f).ok())
            .and_then(|m| m.modified().ok());
        let before = self.configs.insert(root.to_path_buf(), stamp);
        if before.is_some_and(|b| b != stamp) {
            self.broker
                .publish("config.changed", json!({"project": root}), None);
        }
    }

    fn read_services(
        &self,
        root: &std::path::Path,
        workspace: &str,
        socket: Option<PathBuf>,
        seen: &mut BTreeMap<ServiceKey, (String, u64)>,
    ) {
        let services = socket
            .and_then(|s| {
                SessionClient::new(s, SESSION_TIMEOUT)
                    .request(&SessionRequest::GetState)
                    .ok()
            })
            .and_then(|r| match r {
                SessionResponse::State { services } => Some(services),
                _ => None,
            })
            .unwrap_or_default();
        let short = |s: &str| s.chars().take(MAX_NAME).collect::<String>();
        for s in services.into_iter().take(MAX_SERVICES) {
            let key = (root.to_path_buf(), workspace.to_string(), short(&s.name));
            seen.insert(key, (short(&s.status), s.seq));
        }
    }

    /// Compare with the last look. A service that appears or disappears is a state change.
    fn publish_services(&mut self, now: BTreeMap<ServiceKey, (String, u64)>) {
        let Some(before) = self.services.replace(now) else {
            return;
        };
        let Some(now) = &self.services else { return };
        let gone = before
            .keys()
            .filter(|k| !now.contains_key(*k))
            .map(|k| (k, "Gone", 0, true, false));
        let current = now.iter().map(|(k, (status, seq))| {
            let old = before.get(k);
            let changed = old.is_none_or(|(s, _)| s != status);
            let output = old.map_or(*seq > 0, |(_, q)| q != seq);
            (k, status.as_str(), *seq, changed, output)
        });
        for ((root, workspace, service), status, seq, changed, output) in current.chain(gone) {
            let params = json!({
                "project": root, "workspace": workspace, "service": service,
                "status": status, "seq": seq,
            });
            if changed {
                self.broker.publish("process.state", params.clone(), None);
            }
            if output {
                let key = format!("output:{}:{workspace}:{service}", root.display());
                self.broker.publish("output.available", params, Some(&key));
            }
        }
    }
}
