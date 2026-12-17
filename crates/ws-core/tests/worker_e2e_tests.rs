use std::collections::HashMap;
use std::fs;
use std::sync::Arc;

use russh::keys::{PrivateKey, PublicKey};
use russh::server::{self, Auth, Msg, Session};
use russh::{Channel, ChannelId};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use ws_core::worker::agent::run_agent_with_host_config;
use ws_core::worker::config::{
    save_worker_host_config, strip_private_for_worker, WorkerConfig, WorkerHostConfig,
};
use ws_core::worker::protocol::AgentResponse;
use ws_core::worker::ssh::{HostKeyPolicy, SshSession};
use ws_core::worker::ssh_config::ResolvedSshTarget;
use ws_core::worker::sync::AgentConnection;
use ws_core::worker::WorkerOrchestrator;

#[tokio::test]
async fn test_agent_protocol_full_sync_and_pull_preserves_remote_cache() {
    let local_dir = TempDir::new().unwrap();
    let remote_root = TempDir::new().unwrap();

    // Populate local worktree with tracked files, .gitignore, and an ignored file
    fs::write(local_dir.path().join(".gitignore"), "target/\n*.log\n.env\n").unwrap();
    fs::create_dir_all(local_dir.path().join("src")).unwrap();
    fs::write(local_dir.path().join("src/main.rs"), "fn main() { println!(\"v1\"); }\n").unwrap();
    fs::write(local_dir.path().join("src/old.rs"), "pub fn old() {}\n").unwrap();
    fs::write(local_dir.path().join("debug.log"), "ignored locally").unwrap();
    fs::write(local_dir.path().join(".env"), "LOCAL_FORCE=1\n").unwrap();

    // Pre-populate a remote build cache inside the remote worktree that MUST be preserved
    let remote_proj = remote_root.path().join("demo");
    let remote_wt = remote_proj.join("workspaces/feat/app");
    fs::create_dir_all(remote_wt.join("target/release")).unwrap();
    fs::write(remote_wt.join("target/release/app-bin"), b"compiled-binary-v1").unwrap();

    let host_cfg_path = remote_root.path().join("worker-host.yml");
    save_worker_host_config(
        &host_cfg_path,
        &WorkerHostConfig {
            enabled: true,
            enabled_at: Some("2026-12-12T18:00:00Z".to_string()),
            allowed_root: remote_root.path().to_string_lossy().to_string(),
            ssh_port: 22,
            container_runtime: Some("docker".to_string()),
            mise_bin: Some("/usr/local/bin/mise".to_string()),
            allow_sys_packages: false,
            pkg_manager: Some("apt".to_string()),
            services: HashMap::new(),
        },
    )
    .unwrap();

    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    let agent_task =
        tokio::spawn(async move { run_agent_with_host_config(srv_r, srv_w, Some(host_cfg_path)).await });

    let mut agent = AgentConnection::new(client_io);
    let ver = agent.hello().await.unwrap();
    assert!(!ver.is_empty());

    let sys = agent.system_status().await.unwrap();
    assert!(matches!(sys, AgentResponse::SystemStatus { cpus, .. } if cpus >= 1));

    let (proj_dir, existed) = agent
        .ensure_project("demo", &remote_root.path().to_string_lossy())
        .await
        .unwrap();
    assert!(!existed);
    assert_eq!(proj_dir, remote_proj.to_string_lossy());

    // Push sanitized ws-project.yml
    let raw_cfg = "schema_version: 3\nenv:\n  APP: demo\nprivate:\n  LOCAL_SECRET: nope\n";
    let sanitized = strip_private_for_worker(raw_cfg, &HashMap::new()).unwrap();
    agent
        .push_single_file("", "ws-project.yml", sanitized.into_bytes(), 0o644)
        .await
        .unwrap();
    assert!(remote_proj.join("ws-project.yml").is_file());
    assert!(!fs::read_to_string(remote_proj.join("ws-project.yml"))
        .unwrap()
        .contains("LOCAL_SECRET"));

    // 1. Initial sync (force-include .env, respect .gitignore)
    let stats1 = agent
        .sync_directory(
            local_dir.path(),
            "workspaces/feat/app",
            &[],
            &[".env".to_string()],
            true,
            true,
        )
        .await
        .unwrap();
    assert_eq!(stats1.uploaded_files, 4); // .gitignore, src/main.rs, src/old.rs, .env
    assert_eq!(stats1.deleted_files, 0);
    assert!(remote_wt.join("src/main.rs").is_file());
    assert!(remote_wt.join(".env").is_file());
    assert!(!remote_wt.join("debug.log").exists());
    // Remote build cache MUST still exist!
    assert_eq!(
        fs::read(remote_wt.join("target/release/app-bin")).unwrap(),
        b"compiled-binary-v1"
    );

    // 2. Incremental sync: modify one file, delete another
    fs::write(local_dir.path().join("src/main.rs"), "fn main() { println!(\"v2\"); }\n").unwrap();
    fs::remove_file(local_dir.path().join("src/old.rs")).unwrap();

    let stats2 = agent
        .sync_directory(
            local_dir.path(),
            "workspaces/feat/app",
            &[],
            &[".env".to_string()],
            true,
            true,
        )
        .await
        .unwrap();
    assert_eq!(stats2.uploaded_files, 1);
    assert_eq!(stats2.deleted_files, 1);
    assert_eq!(stats2.unchanged_files, 2); // .gitignore + .env
    assert!(!remote_wt.join("src/old.rs").exists());
    assert!(fs::read_to_string(remote_wt.join("src/main.rs"))
        .unwrap()
        .contains("v2"));
    // Remote build cache STILL untouched!
    assert!(remote_wt.join("target/release/app-bin").is_file());

    // 3. Pull artifact back from worker
    let (pulled_count, pulled_bytes, missing) = agent
        .pull_paths(
            "workspaces/feat/app",
            local_dir.path(),
            &[
                "target/release/app-bin".to_string(),
                "nonexistent.bin".to_string(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(pulled_count, 1);
    assert_eq!(pulled_bytes, b"compiled-binary-v1".len() as u64);
    assert_eq!(missing, vec!["nonexistent.bin".to_string()]);
    assert_eq!(
        fs::read(local_dir.path().join("target/release/app-bin")).unwrap(),
        b"compiled-binary-v1"
    );

    // 4. Large file (>4 MiB) streamed via PushChunk
    let large_data: Vec<u8> = (0..(5 * 1024 * 1024 + 123))
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    fs::write(local_dir.path().join("big.pack"), &large_data).unwrap();
    let stats_large = agent
        .sync_directory(
            local_dir.path(),
            "workspaces/feat/app",
            &[],
            &[".env".to_string()],
            true,
            true,
        )
        .await
        .unwrap();
    assert_eq!(stats_large.uploaded_files, 1);
    assert_eq!(
        fs::read(remote_wt.join("big.pack")).unwrap(),
        large_data
    );

    agent.shutdown().await;
    agent_task.await.unwrap().unwrap();
}

// ==================== In-Process russh Server E2E Test ====================

#[derive(Clone)]
struct MockSshServer {
    allowed_pubkey: PublicKey,
    host_cfg_path: std::path::PathBuf,
}

impl server::Server for MockSshServer {
    type Handler = MockSshHandler;
    fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
        MockSshHandler {
            allowed_pubkey: self.allowed_pubkey.clone(),
            host_cfg_path: self.host_cfg_path.clone(),
            channels: HashMap::new(),
        }
    }
}

struct MockSshHandler {
    allowed_pubkey: PublicKey,
    host_cfg_path: std::path::PathBuf,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl server::Handler for MockSshHandler {
    type Error = russh::Error;

    async fn auth_publickey(
        &mut self,
        _user: &str,
        public_key: &PublicKey,
    ) -> std::result::Result<Auth, Self::Error> {
        if public_key == &self.allowed_pubkey {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: None,
                partial_success: false,
            })
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> std::result::Result<bool, Self::Error> {
        self.channels.insert(channel.id(), channel);
        Ok(true)
    }

    async fn exec_request(
        &mut self,
        channel_id: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> std::result::Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).to_string();
        let _ = session.channel_success(channel_id);

        if cmd.contains("_worker-agent") {
            if let Some(ch) = self.channels.remove(&channel_id) {
                let cfg_path = self.host_cfg_path.clone();
                tokio::spawn(async move {
                    let stream = ch.into_stream();
                    let (r, w) = tokio::io::split(stream);
                    let _ = run_agent_with_host_config(r, w, Some(cfg_path)).await;
                });
            }
            return Ok(());
        }

        // Echo command test
        let _ = session.data(channel_id, format!("ran:{}\n", cmd).into());
        let exit_code = if cmd.contains("fail") { 42 } else { 0 };
        let _ = session.exit_status_request(channel_id, exit_code);
        let _ = session.eof(channel_id);
        let _ = session.close(channel_id);
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut Session,
    ) -> std::result::Result<bool, Self::Error> {
        let addr = format!("{}:{}", host_to_connect, port_to_connect);
        match TcpStream::connect(&addr).await {
            Ok(mut target) => {
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
                });
                Ok(true)
            }
            Err(_) => Ok(false),
        }
    }
}

#[tokio::test]
async fn test_russh_e2e_exec_agent_and_port_forward() {
    // Generate ephemeral server and client Ed25519 keys
    let server_key = PrivateKey::random(&mut rand_core_os(), russh::keys::Algorithm::Ed25519).unwrap();
    let client_key = PrivateKey::random(&mut rand_core_os(), russh::keys::Algorithm::Ed25519).unwrap();

    let key_dir = TempDir::new().unwrap();
    let client_key_path = key_dir.path().join("id_ed25519");
    let pem = client_key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .unwrap();
    fs::write(&client_key_path, pem.as_bytes()).unwrap();

    let mut srv_cfg = server::Config::default();
    srv_cfg.keys.push(server_key);
    let srv_cfg = Arc::new(srv_cfg);

    let ssh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ssh_port = ssh_listener.local_addr().unwrap().port();

    let host_cfg_path = key_dir.path().join("worker-host.yml");
    let mut server = MockSshServer {
        allowed_pubkey: client_key.public_key().clone(),
        host_cfg_path: host_cfg_path.clone(),
    };
    tokio::spawn(async move {
        let _ = server::Server::run_on_socket(&mut server, srv_cfg, &ssh_listener).await;
    });

    // Start a tiny remote echo service to test SSH port forwarding
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = echo_listener.accept().await {
            let mut buf = [0u8; 64];
            if let Ok(n) = sock.read(&mut buf).await {
                let _ = sock.write_all(&buf[..n]).await;
            }
        }
    });

    let mut w_cfg = WorkerConfig::new("127.0.0.1");
    w_cfg.port = Some(ssh_port);
    w_cfg.user = Some("tester".to_string());
    w_cfg.identity_file = Some(client_key_path.to_string_lossy().to_string());

    // 0a. Before worker opt-in, verify_config MUST fail with guidance to run 'ws worker enable'
    let err = WorkerOrchestrator::verify_config("testbox", &w_cfg, HostKeyPolicy::AcceptAny)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("ws worker enable"),
        "expected opt-in error, got: {}",
        err
    );

    // 0b. After worker runs `ws worker enable`, verify_config succeeds
    save_worker_host_config(
        &host_cfg_path,
        &WorkerHostConfig {
            enabled: true,
            enabled_at: Some("2026-12-12T18:00:00Z".to_string()),
            allowed_root: key_dir.path().to_string_lossy().to_string(),
            ssh_port,
            container_runtime: Some("podman".to_string()),
            mise_bin: Some("/home/u/.local/bin/mise".to_string()),
            allow_sys_packages: true,
            pkg_manager: Some("apt".to_string()),
            services: HashMap::new(),
        },
    )
    .unwrap();
    let report = WorkerOrchestrator::verify_config("testbox", &w_cfg, HostKeyPolicy::AcceptAny)
        .await
        .unwrap();
    assert_eq!(report.worker_name, "testbox");
    assert_eq!(report.container_runtime, "podman");
    assert_eq!(report.mise_bin, "/home/u/.local/bin/mise");
    assert!(report.allow_sys_packages);
    assert!(report.cpus >= 1);

    let target = ResolvedSshTarget {
        host_alias: "127.0.0.1".to_string(),
        hostname: "127.0.0.1".to_string(),
        port: ssh_port,
        user: "tester".to_string(),
        identity_files: vec![client_key_path],
        proxy_jump: Vec::new(),
    };

    let session = SshSession::connect(&target, HostKeyPolicy::AcceptAny)
        .await
        .unwrap();

    // 1. Exec capture (success & non-zero exit code)
    let (rc, out, _) = session.exec_capture("echo hi").await.unwrap();
    assert_eq!(rc, 0);
    assert_eq!(out.trim(), "ran:echo hi");

    let (rc_fail, _, _) = session.exec_capture("fail").await.unwrap();
    assert_eq!(rc_fail, 42);

    // 2. Agent handshake + sync over real SSH channel
    let stream = session.open_agent_stream("ws").await.unwrap();
    let mut agent = AgentConnection::new(stream);
    let ver = agent.hello().await.unwrap();
    assert!(!ver.is_empty());
    agent.shutdown().await;

    // 3. Direct-tcpip port forwarding
    let (local_fwd_port, fwd_task) = session
        .forward_local_port(0, "127.0.0.1".to_string(), echo_port)
        .await
        .unwrap();
    let mut client_tcp = TcpStream::connect(("127.0.0.1", local_fwd_port))
        .await
        .unwrap();
    client_tcp.write_all(b"ping-worker").await.unwrap();
    let mut resp = [0u8; 11];
    client_tcp.read_exact(&mut resp).await.unwrap();
    assert_eq!(&resp, b"ping-worker");

    fwd_task.abort();
    session.close().await;

    // 4. After worker runs `ws worker disable`, verify_config MUST fail again
    save_worker_host_config(
        &host_cfg_path,
        &WorkerHostConfig {
            enabled: false,
            enabled_at: None,
            allowed_root: key_dir.path().to_string_lossy().to_string(),
            ssh_port,
            container_runtime: None,
            ..Default::default()
        },
    )
    .unwrap();
    let disabled_err =
        WorkerOrchestrator::verify_config("testbox", &w_cfg, HostKeyPolicy::AcceptAny)
            .await
            .unwrap_err();
    assert!(disabled_err.to_string().contains("ws worker enable"));
}

fn rand_core_os() -> russh::keys::ssh_key::rand_core::OsRng {
    russh::keys::ssh_key::rand_core::OsRng
}
