//! Typed client for a workspace session daemon (`<workspace>/.ws/session.sock`): one JSON
//! object per line in each direction. The server lives in `ws-tui`.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use socket2::{Domain, SockAddr, Socket, Type};

/// The largest response accepted from a session daemon.
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SessionRequest {
    Ping,
    GetState,
    GetScreen { service: String },
    GetScrollback { service: String, offset: usize },
    StreamOutput { service: String },
    RegisterViewer { viewer: String },
    DetachViewer { viewer: String },
    RestartService { service: String },
    SendInput { service: String, data: Vec<u8> },
    StopAll,
    StopService { service: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Service {
    pub name: String,
    pub status: String,
    pub port: u16,
    #[serde(default)]
    pub ports: Vec<u16>,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SessionResponse {
    Pong,
    State { services: Vec<Service> },
    Screen { lines: Vec<String>, offset: usize },
    Output { data: Vec<u8> },
    Viewers { viewers: Vec<String> },
    Success,
    Error { message: String },
}

pub struct SessionClient {
    socket: PathBuf,
    timeout: Duration,
}

impl SessionClient {
    pub fn new(socket: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            socket: socket.into(),
            timeout,
        }
    }

    /// One request and its response. `timeout` bounds the whole exchange, including the
    /// connect: a server that stalls or trickles cannot hold the caller longer.
    pub fn request(&self, request: &SessionRequest) -> io::Result<SessionResponse> {
        let deadline = Instant::now() + self.timeout;
        let remaining = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
        };
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        // For unix sockets the connect wait is bounded by the send timeout.
        socket.set_write_timeout(Some(remaining()?))?;
        socket.connect(&SockAddr::unix(&self.socket)?)?;
        let mut stream = UnixStream::from(std::os::fd::OwnedFd::from(socket));
        stream.set_write_timeout(Some(remaining()?))?;
        let mut line = serde_json::to_vec(request)?;
        line.push(b'\n');
        stream.write_all(&line)?;
        let mut reply = Vec::new();
        let mut chunk = [0u8; 8192];
        while !reply.ends_with(b"\n") {
            stream.set_read_timeout(Some(remaining()?))?;
            match stream.read(&mut chunk)? {
                0 => break,
                n => reply.extend_from_slice(&chunk[..n]),
            }
            if reply.len() > MAX_RESPONSE {
                return Err(io::Error::other("session response too large"));
            }
        }
        Ok(serde_json::from_slice(&reply)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trickling_server_cannot_outlast_the_deadline() {
        let dir = std::env::temp_dir().join(format!("ws-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            while stream.write_all(b" ").is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let started = Instant::now();
        let client = SessionClient::new(&path, Duration::from_millis(300));
        assert!(client.request(&SessionRequest::Ping).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
