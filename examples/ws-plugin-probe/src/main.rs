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

/// Answer a `plugin.call`. `probe.relay` passes the call on, which is how cycles and
/// depth get exercised.
fn answer(host: &mut Host, request: &Value) -> std::io::Result<()> {
    let params = &request["params"];
    let outcome = match request["method"].as_str() {
        Some("probe.echo") => {
            json!({"result": {"params": params, "caller": request["caller"]}})
        }
        Some("probe.relay") => {
            let mut reply = host.call("plugin.call", params)?;
            let key = if reply.get("error").is_some() {
                "error"
            } else {
                "result"
            };
            json!({key: reply[key].take()})
        }
        _ => json!({"error": {"code": "unknown_method", "message": "no such method",
            "retryable": false}}),
    };
    let mut response = outcome;
    response["id"] = request["id"].clone();
    writeln!(host.writer, "{response}")
}

/// `ws probe-cli ...`: the plugin's command, on the user's terminal.
fn command(host: &mut Host) -> Result<i32, Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut words: Vec<&str> = args.iter().map(String::as_str).collect();
    // `ws @name probe-cli ...` arrives as `probe-cli @name ...`.
    if words.first().is_some_and(|w| w.starts_with('@')) {
        println!("workspace={}", words.remove(0));
    }
    match words.as_slice() {
        // Echo the arguments, the directory and a line of stdin; exit as told.
        ["echo", code, rest @ ..] => {
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            println!("args={rest:?}");
            println!("cwd={}", std::env::current_dir()?.display());
            println!("stdin={}", line.trim_end());
            eprintln!("to stderr");
            Ok(code.parse()?)
        }
        ["read", path] => {
            println!("{}", outcome(std::fs::read(path).map(drop)));
            Ok(0)
        }
        ["call", plugin, method, params] => {
            let params: Value = serde_json::from_str(params)?;
            let request = json!({"plugin": plugin, "method": method, "params": params});
            println!("{}", host.call("plugin.call", &request)?);
            Ok(0)
        }
        // Keep using the API until killed.
        ["poll"] => {
            println!("polling");
            loop {
                host.call("core.info", &Value::Null)?;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        // Wait for a signal, without handling it.
        ["sleep"] => {
            println!("sleeping");
            std::thread::sleep(std::time::Duration::from_secs(60));
            Ok(0)
        }
        _ => Err("unknown probe command".into()),
    }
}

fn run() -> Result<i32, Box<dyn std::error::Error>> {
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

    match std::env::var("WS_PLUGIN_MODE").as_deref() {
        Ok("command") => return command(&mut host),
        // Started for one call: answer it, then wait to be stopped.
        Ok("call") => {
            while let Some(message) = host.read()? {
                if message.get("id").is_some() && message.get("method").is_some() {
                    answer(&mut host, &message)?;
                }
            }
            return Ok(0);
        }
        _ => {}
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
    Ok(0)
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            // stderr ends up in the daemon log as `[plugin:<id>]`.
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
