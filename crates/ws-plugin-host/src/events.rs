//! Who is listening for what. Publishing with no subscriber costs a map lookup, and sources
//! that would have to poll ask [`Broker::wants`] first.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Value};
use ws_plugin_api::{ErrorCode, Manifest, Permission, RpcError, WsPermission};

use crate::conn::Outbox;

/// The events a plugin may subscribe to: declared in its manifest, with `ws.events` and
/// the permission that covers the data the event carries.
pub fn allowed_events(m: &Manifest, granted: &[Permission]) -> BTreeSet<String> {
    let has = |p| granted.contains(&Permission::Ws(p));
    if !has(WsPermission::Events) {
        return BTreeSet::new();
    }
    m.events
        .iter()
        .filter(|e| match e.as_str() {
            "tick" => true,
            "process.state" => has(WsPermission::ProcessRead),
            "output.available" => has(WsPermission::ProcessOutput),
            _ => has(WsPermission::WorkspacesRead),
        })
        .cloned()
        .collect()
}

struct Subscriber {
    outbox: Arc<Outbox>,
    allowed: BTreeSet<String>,
    active: BTreeSet<String>,
}

#[derive(Default)]
pub struct Broker {
    subscribers: Mutex<HashMap<String, Subscriber>>,
}

impl Broker {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Subscriber>> {
        self.subscribers.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn join(&self, id: &str, outbox: Arc<Outbox>, allowed: BTreeSet<String>) {
        let subscriber = Subscriber {
            outbox,
            allowed,
            active: BTreeSet::new(),
        };
        self.lock().insert(id.to_string(), subscriber);
    }

    /// Remove a connection, unless a newer one for the same plugin has replaced it.
    pub fn leave(&self, id: &str, outbox: &Arc<Outbox>) {
        let mut subs = self.lock();
        if subs.get(id).is_some_and(|s| Arc::ptr_eq(&s.outbox, outbox)) {
            subs.remove(id);
        }
    }

    /// All or nothing: one event that is not allowed subscribes to none of them.
    pub fn subscribe(&self, id: &str, events: &[String]) -> Result<(), RpcError> {
        let mut subs = self.lock();
        let s = subs
            .get_mut(id)
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "not registered"))?;
        if let Some(bad) = events.iter().find(|e| !s.allowed.contains(*e)) {
            return Err(RpcError::new(
                ErrorCode::CapabilityDenied,
                format!("event '{bad}' is not declared in the manifest and granted"),
            ));
        }
        s.active.extend(events.iter().cloned());
        Ok(())
    }

    pub fn unsubscribe(&self, id: &str, events: &[String]) {
        if let Some(s) = self.lock().get_mut(id) {
            s.active.retain(|e| !events.contains(e));
        }
    }

    pub fn wants(&self, event: &str) -> bool {
        self.lock().values().any(|s| s.active.contains(event))
    }

    /// Queue the event for its subscribers. With a `coalesce` key only the newest queued
    /// event of that key is kept.
    pub fn publish(&self, event: &str, params: Value, coalesce: Option<&str>) {
        let subs = self.lock();
        let mut listeners = subs
            .values()
            .filter(|s| s.active.contains(event))
            .peekable();
        if listeners.peek().is_none() {
            return;
        }
        let line = format!("{}\n", json!({"method": event, "params": params}));
        for s in listeners {
            s.outbox.push(line.clone(), coalesce);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn only_allowed_and_subscribed_events_are_delivered() {
        let broker = Broker::default();
        let outbox = Outbox::new(1000);
        broker.join("p", Arc::clone(&outbox), set(&["tick"]));
        assert!(!broker.wants("tick"));
        let denied = broker
            .subscribe("p", &["tick".into(), "process.state".into()])
            .unwrap_err();
        assert_eq!(denied.code, ErrorCode::CapabilityDenied);
        assert!(!broker.wants("tick"), "all or nothing");
        broker.subscribe("p", &["tick".into()]).unwrap();
        assert!(broker.wants("tick"));
        broker.publish("process.state", json!({}), None);
        broker.publish("tick", json!({"n": 1}), None);
        assert_eq!(
            outbox.pop().unwrap(),
            "{\"method\":\"tick\",\"params\":{\"n\":1}}\n"
        );
        // A stale connection leaving must not remove its replacement.
        broker.leave("p", &Outbox::new(1));
        assert!(broker.wants("tick"));
        broker.leave("p", &outbox);
        assert!(!broker.wants("tick"));
    }
}
