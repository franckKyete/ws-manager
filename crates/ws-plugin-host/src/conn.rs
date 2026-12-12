//! One plugin connection: NDJSON over the plugin's socketpair. Identity comes from the
//! fd the plugin was spawned with, so there is no token. A bounded outbox keeps a slow
//! plugin from stalling the host.

use std::collections::{BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use serde_json::{json, Value};
use ws_plugin_api::protocol::{decode, encode, MAX_LINE_BYTES};
use ws_plugin_api::{
    method_permission, ErrorCode, Gate, Message, Permission, ProtocolError, Request, Response,
    RpcError, PROTOCOL_VERSION,
};

use crate::audit::{AuditLog, Event, Kind};
use crate::events::Broker;
use crate::policy::Policy;

pub const OUTBOX_BYTES: usize = 4 * 1024 * 1024;
pub const RPC_TIMEOUT_MS: u64 = 30_000;
/// Sustained requests per second and burst; beyond it the plugin is made to wait.
const REQUEST_RATE: (f64, f64) = (100.0, 200.0);
/// Audited denials per second and burst, so a plugin cannot rotate the history away.
const DENIAL_RATE: (f64, f64) = (1.0, 20.0);

/// A token bucket.
pub struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl Bucket {
    pub fn new((rate, burst): (f64, f64)) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last: Instant::now(),
        }
    }

    pub fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        self.last = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

struct OutboxInner {
    queue: VecDeque<(Option<String>, String)>,
    bytes: usize,
    closed: bool,
    overflowed: bool,
}

/// Bounded outbound queue. Entries pushed with a coalescing key replace an older entry
/// with the same key (`output.available` keeps only the latest); everything else is
/// never dropped. If the plugin cannot keep up, [`Outbox::overflowed`] turns true and the
/// supervisor restarts it.
pub struct Outbox {
    inner: Mutex<OutboxInner>,
    cv: Condvar,
    cap: usize,
}

impl Outbox {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(OutboxInner {
                queue: VecDeque::new(),
                bytes: 0,
                closed: false,
                overflowed: false,
            }),
            cv: Condvar::new(),
            cap,
        })
    }

    /// Queue a line (already newline-terminated). Returns false on overflow.
    pub fn push(&self, line: String, coalesce: Option<&str>) -> bool {
        let mut g = self.inner.lock().unwrap();
        if let Some(key) = coalesce {
            if let Some(i) = g.queue.iter().position(|(k, _)| k.as_deref() == Some(key)) {
                let (_, old) = g.queue.remove(i).unwrap();
                g.bytes -= old.len();
            }
        }
        // A single large response is fine; a backlog beyond the cap is not.
        if !g.queue.is_empty() && g.bytes + line.len() > self.cap {
            g.overflowed = true;
            return false;
        }
        g.bytes += line.len();
        g.queue.push_back((coalesce.map(String::from), line));
        self.cv.notify_one();
        true
    }

    /// Queue the host's own request behind the replies already waiting: it is not part of
    /// a backlog the plugin caused, so the cap does not apply.
    fn push_request(&self, line: String) {
        let mut g = self.inner.lock().unwrap();
        g.bytes += line.len();
        g.queue.push_back((None, line));
        self.cv.notify_one();
    }

    pub fn overflowed(&self) -> bool {
        self.inner.lock().unwrap().overflowed
    }

    pub fn close(&self) {
        self.inner.lock().unwrap().closed = true;
        self.cv.notify_all();
    }

    pub(crate) fn pop(&self) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        loop {
            if let Some((_, line)) = g.queue.pop_front() {
                g.bytes -= line.len();
                return Some(line);
            }
            if g.closed {
                return None;
            }
            g = self.cv.wait(g).unwrap();
        }
    }
}

/// Who is asking, and what the kernel lets them do.
pub struct Caller<'a> {
    pub id: &'a str,
    pub granted: &'a [Permission],
    /// The sandbox this plugin runs in: anything started for it runs in the same one.
    pub policy: &'a Policy,
    /// Set once the plugin is being stopped; long work must give up.
    pub closing: &'a AtomicBool,
    /// The plugins whose `plugin.call`s led here, outermost first.
    pub chain: &'a [String],
}

/// Handles authorized requests. The core API dispatcher plugs in here.
pub trait RequestHandler: Send + Sync {
    fn handle(&self, caller: &Caller, req: &Request) -> Response;

    /// The plugin has stopped: end whatever was started for it.
    fn release(&self, _plugin: &str) {}
}

/// Placeholder handler: every method is unknown until an API is wired in.
pub struct NoApi;

impl RequestHandler for NoApi {
    fn handle(&self, _: &Caller, req: &Request) -> Response {
        Response::err(
            req.id,
            RpcError::new(
                ErrorCode::UnknownMethod,
                format!("method '{}' is not available", req.method),
            ),
        )
    }
}

pub struct ConnInfo {
    pub id: String,
    pub granted: Vec<Permission>,
    pub data_dir: PathBuf,
    pub policy: Policy,
    /// The events this connection may subscribe to.
    pub events: BTreeSet<String>,
    /// Who called, for an instance started by `plugin.call`.
    pub chain: Vec<String>,
}

fn event_names(req: &Request) -> Result<Vec<String>, RpcError> {
    serde_json::from_value(req.params["events"].clone()).map_err(|_| {
        RpcError::new(
            ErrorCode::InvalidRequest,
            "'events' must be a list of event names",
        )
    })
}

fn read_line(r: &mut impl BufRead) -> Result<Option<String>, ProtocolError> {
    let mut buf = Vec::new();
    let n = r
        .by_ref()
        .take(MAX_LINE_BYTES as u64 + 1)
        .read_until(b'\n', &mut buf)
        .map_err(|e| ProtocolError::Invalid(e.to_string()))?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(ProtocolError::TooLarge);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| ProtocolError::Invalid("not UTF-8".into()))
}

/// Check the method's permission against the granted set (the single enforcement point).
fn authorize(granted: &[Permission], method: &str, params: &Value) -> Result<(), RpcError> {
    match method_permission(method) {
        None => Err(RpcError::new(
            ErrorCode::UnknownMethod,
            format!("unknown method '{method}'"),
        )),
        Some(Gate::Open) => Ok(()),
        Some(Gate::PluginCall) => match params["plugin"].as_str() {
            Some(callee) if !granted.contains(&Permission::PluginCall(callee.to_string())) => {
                Err(RpcError::new(
                    ErrorCode::CapabilityDenied,
                    format!("ws.plugin.call:{callee} not granted"),
                ))
            }
            // A missing callee is the handler's to report.
            _ => Ok(()),
        },
        Some(Gate::Ws(p)) if granted.contains(&Permission::Ws(p)) => Ok(()),
        Some(Gate::Ws(p)) => Err(RpcError::new(
            ErrorCode::CapabilityDenied,
            format!("{} not granted", p.name()),
        )),
    }
}

/// Start the writer thread; returns when the socket closes.
pub fn spawn_writer(mut socket: UnixStream, outbox: Arc<Outbox>) {
    std::thread::spawn(move || {
        while let Some(line) = outbox.pop() {
            if socket.write_all(line.as_bytes()).is_err() {
                break;
            }
        }
    });
}

/// Read loop: handshake first, then authorized requests. Runs until the plugin closes,
/// or, when `call` holds a request (with id 1) for the plugin, until it answers.
#[allow(clippy::too_many_arguments)]
pub fn serve(
    socket: UnixStream,
    info: ConnInfo,
    outbox: Arc<Outbox>,
    registered: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    handler: &dyn RequestHandler,
    broker: Arc<Broker>,
    audit: Arc<AuditLog>,
    mut call: Option<String>,
) -> Option<Response> {
    let mut requests = Bucket::new(REQUEST_RATE);
    let mut denials = Bucket::new(DENIAL_RATE);
    let mut reader = BufReader::new(socket);
    let reply = |r: Response| {
        if let Ok(line) = encode(&r) {
            outbox.push(line, None);
        }
    };
    let fail = |id, code, msg: &str| reply(Response::err(id, RpcError::new(code, msg)));

    // Handshake: the first message must be `register` for this plugin and protocol.
    let first = match read_line(&mut reader).map(|l| l.map(|l| decode(&l))) {
        Ok(Some(Ok(Message::Request(r)))) if r.method == "register" => r,
        _ => {
            fail(
                0,
                ErrorCode::InvalidRequest,
                "the first message must be 'register'",
            );
            return None;
        }
    };
    let p = &first.params;
    if p["id"] != json!(info.id) {
        fail(
            first.id,
            ErrorCode::InvalidRequest,
            "register id does not match this plugin",
        );
        return None;
    }
    if p["protocol"] != json!(PROTOCOL_VERSION) {
        fail(
            first.id,
            ErrorCode::VersionMismatch,
            &format!("host speaks protocol {PROTOCOL_VERSION}"),
        );
        return None;
    }
    reply(Response::ok(
        first.id,
        json!({
            "host_version": env!("CARGO_PKG_VERSION"),
            "protocol": PROTOCOL_VERSION,
            "granted": info.granted.iter().map(|g| g.to_string()).collect::<Vec<_>>(),
            "data_dir": info.data_dir,
            "limits": {"max_message_bytes": MAX_LINE_BYTES, "rpc_timeout_ms": RPC_TIMEOUT_MS},
        }),
    ));
    broker.join(&info.id, Arc::clone(&outbox), info.events.clone());
    registered.store(true, Ordering::SeqCst);
    let calling = call.is_some();
    if let Some(line) = call.take() {
        outbox.push_request(line);
    }
    let mut answer = None;

    loop {
        match read_line(&mut reader) {
            Ok(None) => break,
            Err(e) => {
                let id = 0;
                fail(id, e.code(), &e.to_string());
                if e == ProtocolError::TooLarge {
                    break;
                }
            }
            Ok(Some(line)) => match decode(&line) {
                Ok(Message::Request(req)) => {
                    while !requests.take(Instant::now()) && !closing.load(Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    // Being stopped or revoked: the old grants no longer apply.
                    if closing.load(Ordering::SeqCst) {
                        fail(
                            req.id,
                            ErrorCode::Unavailable,
                            "the plugin is being stopped",
                        );
                        continue;
                    }
                    match authorize(&info.granted, &req.method, &req.params) {
                        Ok(()) if req.method == "event.subscribe" => reply(
                            match event_names(&req)
                                .and_then(|names| broker.subscribe(&info.id, &names))
                            {
                                Ok(()) => Response::ok(req.id, json!({})),
                                Err(e) => Response::err(req.id, e),
                            },
                        ),
                        Ok(()) if req.method == "event.unsubscribe" => {
                            reply(match event_names(&req) {
                                Ok(names) => {
                                    broker.unsubscribe(&info.id, &names);
                                    Response::ok(req.id, json!({}))
                                }
                                Err(e) => Response::err(req.id, e),
                            })
                        }
                        Ok(()) => {
                            let caller = Caller {
                                id: &info.id,
                                granted: &info.granted,
                                policy: &info.policy,
                                closing: &closing,
                                chain: &info.chain,
                            };
                            reply(handler.handle(&caller, &req))
                        }
                        Err(e) => {
                            if e.code == ErrorCode::CapabilityDenied && denials.take(Instant::now())
                            {
                                let event = Event::now(&info.id, Kind::Denied, req.method.clone());
                                let _ = audit.record(&event);
                            }
                            reply(Response::err(req.id, e));
                        }
                    }
                }
                Ok(Message::Response(response)) if calling && response.id == 1 => {
                    answer = Some(response);
                    break;
                }
                Ok(_) => {} // notifications and stray responses carry nothing to answer
                Err(e) => fail(0, e.code(), &e.to_string()),
            },
        }
    }
    broker.leave(&info.id, &outbox);
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalescing_keeps_only_the_latest_and_control_lines_are_never_dropped() {
        let o = Outbox::new(1000);
        for i in 0..50 {
            assert!(o.push(format!("out {i}\n"), Some("output:web")));
        }
        assert!(o.push("state\n".into(), None));
        assert_eq!(o.pop().unwrap(), "out 49\n"); // only the latest output survives
        assert_eq!(o.pop().unwrap(), "state\n");
        assert!(!o.overflowed());
    }

    #[test]
    fn buckets_allow_a_burst_then_refill_at_their_rate() {
        let mut b = Bucket::new((2.0, 3.0));
        let t = Instant::now();
        assert!((0..3).all(|_| b.take(t)));
        assert!(!b.take(t));
        assert!(b.take(t + std::time::Duration::from_millis(600)));
    }

    #[test]
    fn a_full_queue_overflows_and_flags_the_plugin_for_restart() {
        let o = Outbox::new(100);
        assert!(o.push("x".repeat(60) + "\n", None));
        assert!(!o.push("y".repeat(60) + "\n", None));
        assert!(o.overflowed());
    }

    #[test]
    fn capability_matrix_each_method_needs_exactly_its_own_permission() {
        use ws_plugin_api::WsPermission::{self, *};
        let table: &[(WsPermission, &str)] = &[
            (
                WorkspacesRead,
                "core.info core.paths core.stats project.list project.get workspace.list \
                 workspace.get workspace.status repo.list git.status git.branches env.get \
                 lifecycle.status plugin.list plugin.info",
            ),
            (
                WorkspacesWrite,
                "project.init project.add project.fetch project.sync project.register \
                 project.unregister workspace.create workspace.end repo.add repo.remove \
                 repo.lock repo.unlock env.sync",
            ),
            (GitWrite, "git.push git.pull"),
            (ExecRun, "workspace.exec lifecycle.run"),
            (ProcessRead, "process.list process.get process.state"),
            (
                ProcessOutput,
                "process.output process.screen process.scrollback",
            ),
            (
                ProcessControl,
                "process.start process.stop process.restart process.attach process.detach",
            ),
            (ProcessInput, "process.input"),
            (Events, "event.subscribe event.unsubscribe"),
        ];
        for (own, methods) in table {
            for method in methods.split_whitespace() {
                for (other, _) in table {
                    let result = authorize(&[Permission::Ws(*other)], method, &Value::Null);
                    assert_eq!(result.is_ok(), other == own, "{method} with {other:?}");
                }
                let denied = authorize(&[], method, &Value::Null).unwrap_err();
                assert_eq!(denied.code, ErrorCode::CapabilityDenied, "{method}");
            }
        }
    }

    #[test]
    fn authorization_denies_ungranted_and_rejects_unknown_methods() {
        let granted = vec!["ws.workspaces.read".parse().unwrap()];
        assert!(authorize(&granted, "workspace.list", &Value::Null).is_ok());
        assert!(authorize(&granted, "log.write", &Value::Null).is_ok());
        assert_eq!(
            authorize(&granted, "workspace.create", &Value::Null)
                .unwrap_err()
                .code,
            ErrorCode::CapabilityDenied
        );
        assert_eq!(
            authorize(&granted, "config.set", &Value::Null)
                .unwrap_err()
                .code,
            ErrorCode::UnknownMethod
        );
    }

    #[test]
    fn oversized_lines_are_rejected_without_buffering_them_all() {
        let big = vec![b'a'; MAX_LINE_BYTES + 10];
        assert_eq!(read_line(&mut &big[..]), Err(ProtocolError::TooLarge));
        assert_eq!(read_line(&mut &b"{}\n"[..]), Ok(Some("{}\n".to_string())));
        assert_eq!(read_line(&mut &b""[..]), Ok(None));
    }
}
