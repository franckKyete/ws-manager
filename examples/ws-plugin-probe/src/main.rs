//! The smallest useful `ws` plugin, and the fixture that proves the host works.
//!
//! A plugin talks JSON, one object per line, over the socket it inherits as fd 3. It
//! registers, calls the core API, and listens until told to shut down. Its only writable
//! place is `$WS_PLUGIN_DATA_DIR`.
//!
//! For testing, `script.json` in that directory says what to try; the outcome goes to
//! `report.json` and received events to `events.jsonl`.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use ws_plugin_api::PROTOCOL_VERSION;

struct Host {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
    events: PathBuf,
}

impl Host {
    /// The next line from the host, or `None` once it hangs up.
    fn read(&mut self) -> std::io::Result<Option<Value>> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&line)?))
    }

    /// A notification: record it. Returns false for `shutdown`.
    fn notify(&self, message: &Value) -> std::io::Result<bool> {
        if message["method"] == "shutdown" {
            return Ok(false);
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.events)?;
        writeln!(file, "{message}")?;
        Ok(true)
    }

    /// Call a method and wait for its response; events may arrive in between.
    fn call(&mut self, method: &str, params: &Value) -> std::io::Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"id": id, "method": method, "params": params});
        writeln!(self.writer, "{request}")?;
        loop {
            let Some(message) = self.read()? else {
                return Err(std::io::Error::other("the host hung up"));
            };
            if message["id"] == id {
                return Ok(message);
            }
            if message.get("method").is_some() && !self.notify(&message)? {
                return Err(std::io::Error::other("shutting down"));
            }
        }
    }
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn outcome(result: std::io::Result<()>) -> Value {
    match result {
        Ok(()) => json!("ok"),
        Err(e) => json!(format!("{:?}", e.kind())),
    }
}

/// Try to talk to a unix socket the way its own clients would.
fn knock(path: &str) -> Value {
    let attempt = || -> std::io::Result<String> {
        let mut socket = UnixStream::connect(path)?;
        writeln!(socket, "{}", json!({"type": "Ping"}))?;
        let mut reply = String::new();
        BufReader::new(socket).read_line(&mut reply)?;
        Ok(reply.trim().to_string())
    };
    match attempt() {
        Ok(reply) => json!(reply),
        Err(e) => json!(format!("{:?}", e.kind())),
    }
}

fn save(path: &Path, value: &Value) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, value.to_string())?;
    std::fs::rename(tmp, path)
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let id = std::env::var("WS_PLUGIN_NAME")?;
    let data = PathBuf::from(std::env::var("WS_PLUGIN_DATA_DIR")?);
    // SAFETY: the host passes the connection as fd 3, and nothing else owns it.
    let socket = unsafe { UnixStream::from_raw_fd(3) };
    let mut host = Host {
        reader: BufReader::new(socket.try_clone()?),
        writer: socket,
        next_id: 0,
        events: data.join("events.jsonl"),
    };

    let registered = host.call("register", &json!({"id": id, "protocol": PROTOCOL_VERSION}))?;
    if let Some(error) = registered.get("error") {
        return Err(format!("not registered: {error}").into());
    }

    let script: Value = match std::fs::read(data.join("script.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(_) => json!({"calls": [{"method": "core.info"}]}),
    };
    if let Some(events) = script.get("subscribe") {
        host.call("event.subscribe", &json!({"events": events}))?;
    }
    let mut calls = vec![];
    for call in script["calls"].as_array().into_iter().flatten() {
        let method = call["method"].as_str().unwrap_or_default();
        let response = host.call(method, &call["params"])?;
        calls.push(json!({"method": method, "response": response}));
    }
    // What the sandbox lets us do directly, without asking the host.
    let reads: Map<String, Value> = strings(&script["read"])
        .map(|p| (p.to_string(), outcome(std::fs::read(p).map(drop))))
        .collect();
    let writes: Map<String, Value> = strings(&script["write"])
        .map(|p| (p.to_string(), outcome(std::fs::write(p, "probe"))))
        .collect();
    let knocks: Map<String, Value> = strings(&script["connect"])
        .map(|p| (p.to_string(), knock(p)))
        .collect();
    save(
        &data.join("report.json"),
        &json!({
            "granted": registered["result"]["granted"],
            "calls": calls,
            "reads": reads,
            "writes": writes,
            "connects": knocks,
        }),
    )?;

    while let Some(message) = host.read()? {
        if !host.notify(&message)? {
            break;
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        // stderr ends up in the daemon log as `[plugin:<id>]`.
        eprintln!("{e}");
        std::process::exit(1);
    }
}
