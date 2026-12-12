//! The typed client in `ws-plugin-api` against the real session daemon.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ws_plugin_api::session::{SessionClient, SessionRequest as Req, SessionResponse as Resp};
use ws_tui::daemon::SessionDaemon;
use ws_tui::supervisor::{ProcessSupervisor, ServiceSpec};

#[tokio::test(flavor = "multi_thread")]
async fn typed_client_speaks_the_daemon_protocol() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("session.sock");
    let mut supervisor = ProcessSupervisor::new("demo".into(), None);
    supervisor.register_service(ServiceSpec {
        name: "web".into(),
        command: "echo hello-from-web; sleep 30".into(),
        cwd: tmp.path().display().to_string(),
        env: HashMap::new(),
    });
    supervisor.start_all().await;
    let daemon = SessionDaemon::new("demo".into(), Arc::new(supervisor), socket.clone());
    let server = tokio::spawn(async move { daemon.run().await.map_err(|e| e.to_string()) });

    let client = SessionClient::new(&socket, Duration::from_secs(5));
    let ask = |req: Req| {
        let client = SessionClient::new(&socket, Duration::from_secs(5));
        tokio::task::spawn_blocking(move || client.request(&req).unwrap())
    };
    let start = Instant::now();
    while client.request(&Req::Ping).is_err() {
        assert!(start.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let record = std::fs::metadata(tmp.path().join("session.json")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&record.permissions()) & 0o777,
        0o600
    );

    let screen = loop {
        let Resp::Screen { lines, .. } = ask(Req::GetScreen {
            service: "web".into(),
        })
        .await
        .unwrap() else {
            panic!("expected a screen");
        };
        if lines.iter().any(|l| l.contains("hello-from-web")) {
            break lines;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(!screen.is_empty());
    let Resp::State { services } = ask(Req::GetState).await.unwrap() else {
        panic!("expected state");
    };
    assert!(services[0].name == "web" && services[0].seq > 0);
    assert_eq!(
        ask(Req::RegisterViewer { viewer: "a".into() })
            .await
            .unwrap(),
        Resp::Viewers {
            viewers: vec!["a".into()]
        }
    );
    assert_eq!(
        ask(Req::DetachViewer { viewer: "a".into() }).await.unwrap(),
        Resp::Viewers { viewers: vec![] }
    );
    assert!(matches!(
        ask(Req::GetScreen {
            service: "nope".into()
        })
        .await
        .unwrap(),
        Resp::Error { .. }
    ));
    assert!(matches!(
        ask(Req::GetScrollback {
            service: "web".into(),
            offset: 1000
        })
        .await
        .unwrap(),
        Resp::Screen { .. }
    ));
    // A stream carries what the service prints from now on: a restart makes it speak.
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    std::io::Write::write_all(
        &mut stream,
        b"{\"type\":\"StreamOutput\",\"service\":\"web\"}\n",
    )
    .unwrap();
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(stream));
    let mut next = move || serde_json::from_str::<Resp>(&lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(next(), Resp::Success);
    assert_eq!(
        ask(Req::RestartService {
            service: "web".into()
        })
        .await
        .unwrap(),
        Resp::Success
    );
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("hello-from-web") {
        if let Resp::Output { data } = next() {
            seen.extend(data);
        }
    }
    assert_eq!(ask(Req::StopAll).await.unwrap(), Resp::Success);
    server.await.unwrap().unwrap();
    assert!(!tmp.path().join("session.json").exists());
}
