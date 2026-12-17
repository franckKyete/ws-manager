use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::errors::{Result, WSError};

pub const PROTOCOL_VERSION: u32 = 4;
/// Max single frame size (64 MiB compressed).
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Target uncompressed batch size per PushBatch frame (~4 MiB).
pub const TARGET_BATCH_BYTES: usize = 4 * 1024 * 1024;
/// Files larger than this are streamed via `PushChunk` in chunks of this size (4 MiB).
pub const LARGE_FILE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub rel_path: String,
    pub size: u64,
    pub mtime_secs: i64,
    pub mode: u32,
    pub blake3: [u8; 32],
    pub is_symlink: bool,
    pub symlink_target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePayload {
    pub rel_path: String,
    pub mode: u32,
    pub mtime_secs: i64,
    pub is_symlink: bool,
    pub symlink_target: Option<String>,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentRequest {
    Hello {
        protocol_version: u32,
        ws_version: String,
    },
    SystemStatus,
    EnsureProject {
        project_name: String,
        remote_root: String,
    },
    ScanManifest {
        root_rel: String,
        excludes: Vec<String>,
        includes: Vec<String>,
        respect_gitignore: bool,
    },
    PushBatch {
        root_rel: String,
        zstd_payload: Vec<u8>,
    },
    DeletePaths {
        root_rel: String,
        paths: Vec<String>,
    },
    PullPaths {
        root_rel: String,
        paths: Vec<String>,
    },
    Shutdown,
    PushChunk {
        root_rel: String,
        rel_path: String,
        offset: u64,
        total_size: u64,
        mode: u32,
        mtime_secs: i64,
        zstd_chunk: Vec<u8>,
        is_last: bool,
    },
    /// Enumerate files and sizes for a pull request so the client can stream chunks with progress.
    PullManifest {
        root_rel: String,
        paths: Vec<String>,
    },
    /// Stream a single compressed chunk of a remote file back to the client.
    PullChunk {
        root_rel: String,
        rel_path: String,
        offset: u64,
        max_bytes: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentResponse {
    HelloAck {
        protocol_version: u32,
        ws_version: String,
        ok: bool,
        message: Option<String>,
    },
    SystemStatus {
        hostname: String,
        os: String,
        arch: String,
        cpus: usize,
        load_avg: String,
        mem_free_mb: u64,
        disk_free_gb: u64,
        container_runtime: String,
        mise_bin: String,
        pkg_manager: String,
        allow_sys_packages: bool,
    },
    ProjectReady {
        remote_project_dir: String,
        already_existed: bool,
    },
    Manifest {
        entries: Vec<ManifestEntry>,
    },
    Ack {
        count: usize,
        bytes: u64,
    },
    PullBatch {
        zstd_payload: Vec<u8>,
        missing: Vec<String>,
    },
    PullManifest {
        entries: Vec<ManifestEntry>,
        missing: Vec<String>,
    },
    PullChunk {
        zstd_chunk: Vec<u8>,
        raw_len: usize,
        is_last: bool,
    },
    Error {
        message: String,
    },
}

pub fn compress_files(files: &[FilePayload]) -> Result<Vec<u8>> {
    let raw = bincode::serialize(files)
        .map_err(|e| WSError::Worker(format!("Failed to serialize file batch: {}", e)))?;
    zstd::encode_all(raw.as_slice(), 3)
        .map_err(|e| WSError::Worker(format!("Failed to compress file batch: {}", e)))
}

pub fn decompress_files(zstd_payload: &[u8]) -> Result<Vec<FilePayload>> {
    let raw = zstd::decode_all(zstd_payload)
        .map_err(|e| WSError::Worker(format!("Failed to decompress file batch: {}", e)))?;
    bincode::deserialize(&raw)
        .map_err(|e| WSError::Worker(format!("Failed to deserialize file batch: {}", e)))
}

pub fn compress_bytes(raw: &[u8]) -> Result<Vec<u8>> {
    zstd::encode_all(raw, 3)
        .map_err(|e| WSError::Worker(format!("Failed to compress chunk: {}", e)))
}

pub fn decompress_bytes(zstd_payload: &[u8]) -> Result<Vec<u8>> {
    zstd::decode_all(zstd_payload)
        .map_err(|e| WSError::Worker(format!("Failed to decompress chunk: {}", e)))
}

pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = bincode::serialize(msg)
        .map_err(|e| WSError::Worker(format!("Protocol encode error: {}", e)))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(WSError::Worker(format!(
            "Protocol frame too large ({} bytes > {} max)",
            bytes.len(),
            MAX_FRAME_BYTES
        )));
    }
    let len = bytes.len() as u32;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(WSError::Io(e)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(WSError::Worker(format!(
            "Incoming protocol frame too large ({} bytes)",
            len
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let msg = bincode::deserialize(&buf)
        .map_err(|e| WSError::Worker(format!("Protocol decode error: {}", e)))?;
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_frame_and_batch_roundtrip() {
        let payload = FilePayload {
            rel_path: "src/main.rs".to_string(),
            mode: 0o644,
            mtime_secs: 1_700_000_000,
            is_symlink: false,
            symlink_target: None,
            content: b"fn main() { println!(\"hello\"); }\n".to_vec(),
        };
        let compressed = compress_files(&[payload.clone()]).unwrap();
        let req = AgentRequest::PushBatch {
            root_rel: "workspaces/feat/app".to_string(),
            zstd_payload: compressed,
        };

        let mut buf = Vec::new();
        write_frame(&mut buf, &req).await.unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let decoded: AgentRequest = read_frame(&mut cursor).await.unwrap().unwrap();
        match decoded {
            AgentRequest::PushBatch {
                root_rel,
                zstd_payload,
            } => {
                assert_eq!(root_rel, "workspaces/feat/app");
                let files = decompress_files(&zstd_payload).unwrap();
                assert_eq!(files, vec![payload]);
            }
            _ => panic!("unexpected frame variant"),
        }
    }
}
