//! Append-only JSONL audit log: metadata only, never payloads. 0600, rotated at 10 MiB
//! keeping 5 files. It lives outside every plugin's sandbox.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::fsutil::lock_exclusive;

pub const MAX_BYTES: u64 = 10 * 1024 * 1024;
pub const KEEP: usize = 5;
pub const MAX_DETAIL_CHARS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Install,
    Grant,
    Revoke,
    Update,
    Start,
    Stop,
    Denied,
    SandboxFailure,
    Call,
    Uninstall,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub ts: u64,
    pub plugin: String,
    pub kind: Kind,
    /// Metadata such as a method or permission name. Never payload data.
    pub detail: String,
}

impl Event {
    pub fn now(plugin: &str, kind: Kind, detail: impl Into<String>) -> Self {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            ts,
            plugin: plugin.into(),
            kind,
            // Metadata only: one line, bounded, no control characters.
            detail: detail
                .into()
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .take(MAX_DETAIL_CHARS)
                .collect(),
        }
    }
}

pub struct AuditLog {
    path: PathBuf,
    max_bytes: u64,
}

impl AuditLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            max_bytes: MAX_BYTES,
        }
    }

    #[cfg(test)]
    fn with_max(path: &std::path::Path, max_bytes: u64) -> Self {
        Self {
            path: path.into(),
            max_bytes,
        }
    }

    pub fn record(&self, event: &Event) -> io::Result<()> {
        let _lock = lock_exclusive(&self.path.with_extension("lock"))?;
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.max_bytes) {
            self.rotate()?;
        }
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        let mut line = serde_json::to_vec(event).map_err(io::Error::other)?;
        line.push(b'\n');
        f.write_all(&line)
    }

    fn numbered(&self, n: usize) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        s.into()
    }

    /// `audit.jsonl.4` is dropped, each `.N` becomes `.N+1`, the live file becomes `.1`.
    fn rotate(&self) -> io::Result<()> {
        let _ = fs::remove_file(self.numbered(KEEP - 1));
        for n in (1..KEEP - 1).rev() {
            if self.numbered(n).exists() {
                fs::rename(self.numbered(n), self.numbered(n + 1))?;
            }
        }
        fs::rename(&self.path, self.numbered(1))
    }

    /// Events from the rotated files (oldest first) and the live file. Unparsable lines
    /// are skipped.
    pub fn read_all(&self) -> io::Result<Vec<Event>> {
        let mut events = Vec::new();
        let files = (1..KEEP)
            .rev()
            .map(|n| self.numbered(n))
            .chain([self.path.clone()]);
        for file in files {
            match fs::read_to_string(&file) {
                Ok(t) => events.extend(t.lines().filter_map(|l| serde_json::from_str(l).ok())),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn appends_jsonl_with_private_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let log = AuditLog::new(tmp.path().join("audit.jsonl"));
        log.record(&Event::now("probe", Kind::Grant, "ws.workspaces.read"))
            .unwrap();
        log.record(&Event::now("probe", Kind::Denied, "workspace.create"))
            .unwrap();
        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].kind, Kind::Denied);
        assert_eq!(
            fs::metadata(&log.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn rotates_keeping_five_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("audit.jsonl");
        let log = AuditLog::with_max(&path, 100);
        for i in 0..60 {
            log.record(&Event::now("probe", Kind::Start, format!("run {i}")))
                .unwrap();
        }
        let files = |n| fs::metadata(log.numbered(n)).is_ok();
        assert!(path.exists() && files(1) && files(2) && files(3) && files(4));
        assert!(!files(5), "at most {KEEP} files are kept");
        assert_eq!(log.read_all().unwrap().last().unwrap().detail, "run 59");
    }

    #[test]
    fn detail_is_single_line_and_bounded_and_history_spans_rotation() {
        let e = Event::now("probe", Kind::Denied, format!("a\nb{}", "x".repeat(1000)));
        assert!(!e.detail.contains('\n') && e.detail.chars().count() == MAX_DETAIL_CHARS);
        let tmp = tempfile::tempdir().unwrap();
        let log = AuditLog::with_max(&tmp.path().join("audit.jsonl"), 100);
        for i in 0..8 {
            log.record(&Event::now("probe", Kind::Start, format!("run {i}")))
                .unwrap();
        }
        let all = log.read_all().unwrap();
        assert_eq!(all.len(), 8);
        assert_eq!(all[0].detail, "run 0");
    }
}
