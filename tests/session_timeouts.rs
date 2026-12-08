// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

use etr::protocol::{
    Disconnect, Envelope, ForwardProto, Heartbeat, Payload, SessionAccept, SessionOpen, StreamOpen,
    StreamType,
};
use etr::quic::{self, TAG_CONTROL, TAG_FORWARD, TAG_PTY};
use etr::sessions::{SessionStatus, list_sessions_in, process_is_live_etrs};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

fn etrs_bin() -> &'static str {
    env!("CARGO_BIN_EXE_etrs")
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

struct DaemonGuard {
    pid: u32,
    port: u16,
    cert: Vec<u8>,
    session_id: [u8; 16],
    passkey: String,
    base_dir: PathBuf,
    state_home: PathBuf,
    config_home: PathBuf,
    sessions_dir: PathBuf,
}

impl DaemonGuard {
    fn session_file(&self) -> PathBuf {
        self.sessions_dir.join(format!("{}.toml", self.pid))
    }

    fn wait_for_exit(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if !process_is_live_etrs(self.pid) && !self.session_file().exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        !process_is_live_etrs(self.pid) && !self.session_file().exists()
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if process_is_live_etrs(self.pid) {
            let pid = Pid::from_raw(self.pid as i32);
            let _ = kill(pid, Signal::SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && process_is_live_etrs(self.pid) {
                std::thread::sleep(Duration::from_millis(25));
            }
            if process_is_live_etrs(self.pid) {
                let _ = kill(pid, Signal::SIGKILL);
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        std::fs::remove_dir_all(&self.base_dir).ok();
    }
}

fn spawn_etrs(args: &[&str], extra_bootstrap_lines: &[&str]) -> DaemonGuard {
    spawn_etrs_with_cmd(args, "sleep 30", extra_bootstrap_lines)
}

fn spawn_etrs_with_cmd(
    args: &[&str],
    remote_cmd: &str,
    extra_bootstrap_lines: &[&str],
) -> DaemonGuard {
    let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let base_dir = etr::config::fallback_tmp_state_dir()
        .join(format!("it-timeouts-{}-{n}", std::process::id()));
    std::fs::remove_dir_all(&base_dir).ok();

    let state_home = base_dir.join("state");
    let config_home = base_dir.join("config");
    drop(etr::config::open_trusted_dir(&state_home).unwrap());
    drop(etr::config::open_trusted_dir(&config_home).unwrap());

    let session_id: [u8; 16] = rand::random();
    let passkey = "TestPasskey1234567890abcdefghijk".to_string();

    let mut cmd = Command::new(etrs_bin());
    cmd.args(["-b", "127.0.0.1"])
        .args(args)
        .env("SHELL", "/bin/sh")
        .env("XDG_STATE_HOME", &state_home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("ETR_SERVER_NETWORK_TMOUT")
        .env_remove("ETR_SERVER_CONNECT_TMOUT")
        .env_remove("ETR_SERVER_SIGNAL_TMOUT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn etrs");
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}/{passkey}/xterm-256color",
            hex_encode(&session_id)
        )
        .unwrap();
        writeln!(stdin, "ETRCMD:{remote_cmd}").unwrap();
        for line in extra_bootstrap_lines {
            writeln!(stdin, "{line}").unwrap();
        }
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().expect("wait on parent etrs");
    assert!(
        output.status.success(),
        "etrs bootstrap failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut parsed = None;
    for line in stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("PORT ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 3
                && parts[1] == "CERT"
                && let Ok(port) = parts[0].parse::<u16>()
                && let Some(cert) = hex_decode(parts[2])
            {
                parsed = Some((port, cert));
                break;
            }
        }
    }
    let (port, cert) = parsed.expect("etrs did not print PORT/CERT");

    let sessions_dir = state_home.join("etr").join("sessions");
    let pid = wait_for_registered_pid(&sessions_dir, port, Duration::from_secs(10));

    DaemonGuard {
        pid,
        port,
        cert,
        session_id,
        passkey,
        base_dir,
        state_home,
        config_home,
        sessions_dir,
    }
}

fn wait_for_registered_pid(sessions_dir: &Path, port: u16, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(res) = list_sessions_in(sessions_dir)
            && let Some(rec) = res.sessions.into_iter().find(|r| r.port == port)
        {
            return rec.pid;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "timed out waiting for etrs session record for port {port} in {}",
        sessions_dir.display()
    );
}

#[test]
fn test_initial_connect_timeout_expires_and_cleans_registry() {
    let guard = spawn_etrs(&["--connect-timeout", "1"], &[]);
    let res = list_sessions_in(&guard.sessions_dir).unwrap();
    assert_eq!(res.sessions.len(), 1);
    assert_eq!(res.sessions[0].pid, guard.pid);
    assert_eq!(res.sessions[0].state, SessionStatus::Waiting);

    assert!(
        guard.wait_for_exit(Duration::from_secs(5)),
        "etrs daemon {} should exit after 1s initial connect timeout",
        guard.pid
    );
    assert!(!guard.session_file().exists());
}

#[test]
fn test_client_bootstrap_connect_timeout_overrides_default() {
    let guard = spawn_etrs(&[], &["ETRCONNECTTIMEOUT:1"]);
    assert!(
        guard.wait_for_exit(Duration::from_secs(5)),
        "client ETRCONNECTTIMEOUT:1 should override 60s default and exit"
    );
    assert!(!guard.session_file().exists());
}

#[test]
fn test_sigusr1_reaps_disconnected_session_and_honours_signal_timeout() {
    // 1. Default signal_timeout=0: SIGUSR1 reaps waiting/disconnected session promptly.
    let guard_zero = spawn_etrs(&["--connect-timeout", "60", "--signal-timeout", "0"], &[]);
    kill(Pid::from_raw(guard_zero.pid as i32), Signal::SIGUSR1).unwrap();
    assert!(
        guard_zero.wait_for_exit(Duration::from_secs(5)),
        "SIGUSR1 with signal_timeout=0 should terminate waiting daemon"
    );

    // 2. signal_timeout=300: SIGUSR1 is ignored while disconnected < 300s.
    let guard_delay = spawn_etrs(&["--connect-timeout", "60", "--signal-timeout", "300"], &[]);
    kill(Pid::from_raw(guard_delay.pid as i32), Signal::SIGUSR1).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        process_is_live_etrs(guard_delay.pid),
        "SIGUSR1 must be ignored when elapsed < signal_timeout"
    );
    assert!(guard_delay.session_file().exists());
}

#[test]
fn test_etrs_list_and_clean_with_older_than() {
    let guard = spawn_etrs(&["--connect-timeout", "60", "--signal-timeout", "0"], &[]);

    let list_out = Command::new(etrs_bin())
        .arg("--list")
        .env("XDG_STATE_HOME", &guard.state_home)
        .env("XDG_CONFIG_HOME", &guard.config_home)
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_stdout = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_stdout.contains(&guard.pid.to_string()),
        "etrs --list output missing pid {}: {list_stdout}",
        guard.pid
    );
    assert!(
        list_stdout.contains("waiting"),
        "etrs --list output missing waiting state: {list_stdout}"
    );

    // --clean --older-than 300 must skip a freshly started session.
    let clean_skip = Command::new(etrs_bin())
        .args(["--clean", "--older-than", "300"])
        .env("XDG_STATE_HOME", &guard.state_home)
        .env("XDG_CONFIG_HOME", &guard.config_home)
        .output()
        .unwrap();
    assert!(clean_skip.status.success());
    assert!(
        process_is_live_etrs(guard.pid),
        "--clean --older-than 300 must not reap a 0s-old session"
    );

    // --clean without --older-than reaps the waiting session via SIGUSR1.
    let clean_now = Command::new(etrs_bin())
        .arg("--clean")
        .env("XDG_STATE_HOME", &guard.state_home)
        .env("XDG_CONFIG_HOME", &guard.config_home)
        .output()
        .unwrap();
    assert!(clean_now.status.success());
    assert!(
        guard.wait_for_exit(Duration::from_secs(5)),
        "--clean should reap waiting daemon"
    );

    let list_after = Command::new(etrs_bin())
        .arg("--list")
        .env("XDG_STATE_HOME", &guard.state_home)
        .env("XDG_CONFIG_HOME", &guard.config_home)
        .output()
        .unwrap();
    assert!(list_after.status.success());
    let after_stdout = String::from_utf8_lossy(&list_after.stdout);
    assert!(
        after_stdout.contains("No active etrs sessions"),
        "unexpected post-clean --list output: {after_stdout}"
    );
}

#[tokio::test]
async fn test_authenticated_session_ignores_sigusr1_and_uses_reconnect_timeout() {
    let guard = spawn_etrs(&[], &["ETRCONNECTTIMEOUT:60", "ETRRECONNECTTIMEOUT:2"]);

    let cert = rustls::pki_types::CertificateDer::from(guard.cert.clone());
    let cli_cfg = quic::client_config(cert).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(cli_cfg);

    let addr: SocketAddr = ([127, 0, 0, 1], guard.port).into();
    let conn = endpoint
        .connect(addr, "etr")
        .unwrap()
        .await
        .expect("QUIC connect");

    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.unwrap();
    ctrl_send.write_all(&[TAG_CONTROL]).await.unwrap();
    let open = Envelope {
        payload: Some(Payload::SessionOpen(SessionOpen {
            session_id: guard.session_id.to_vec(),
            passkey: guard.passkey.clone(),
            last_received_seq: Default::default(),
            reverse_forwards: vec![],
            gateway_ports: false,
            x11_enabled: false,
            x11_auth_proto: String::new(),
            x11_auth_cookie: vec![],
            bulk_tcp: false,
        })),
    };
    quic::write_msg(&mut ctrl_send, &open).await.unwrap();

    let accept = quic::read_msg(&mut ctrl_recv).await.unwrap().unwrap();
    assert!(matches!(accept.payload, Some(Payload::SessionAccept(_))));

    let (mut pty_send, _pty_recv) = conn.open_bi().await.unwrap();
    pty_send.write_all(&[TAG_PTY]).await.unwrap();

    // Wait for registry to transition to Connected.
    let mut connected_seen = false;
    for _ in 0..80 {
        let res = list_sessions_in(&guard.sessions_dir).unwrap();
        if let Some(rec) = res.sessions.first()
            && rec.state == SessionStatus::Connected
        {
            connected_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(connected_seen, "session did not transition to Connected");

    // SIGUSR1 delivered while connected must be ignored (and drained).
    kill(Pid::from_raw(guard.pid as i32), Signal::SIGUSR1).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        process_is_live_etrs(guard.pid),
        "connected session must ignore SIGUSR1"
    );

    // Control stream must still accept a Heartbeat.
    let hb = Envelope {
        payload: Some(Payload::Heartbeat(Heartbeat::default())),
    };
    quic::write_msg(&mut ctrl_send, &hb).await.unwrap();

    // Abruptly close the QUIC connection (without Disconnect) so etrs enters
    // the reconnect loop.
    conn.close(quinn::VarInt::from_u32(0), b"simulated drop");
    drop((ctrl_send, ctrl_recv, pty_send, _pty_recv, conn));
    endpoint.wait_idle().await;

    // Verify transition to Disconnected — proving the earlier SIGUSR1 was
    // drained and did NOT kill the session immediately on disconnect.
    let mut disconnected_seen = false;
    for _ in 0..60 {
        let res = list_sessions_in(&guard.sessions_dir).unwrap();
        if let Some(rec) = res.sessions.first()
            && rec.state == SessionStatus::Disconnected
        {
            disconnected_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        disconnected_seen,
        "session should enter Disconnected state after drop rather than being killed by earlier SIGUSR1"
    );

    // After the 2s ETRRECONNECTTIMEOUT window expires, etrs exits cleanly.
    assert!(
        guard.wait_for_exit(Duration::from_secs(5)),
        "daemon {} should exit after 2s reconnect timeout",
        guard.pid
    );
    assert!(!guard.session_file().exists());
}

#[test]
fn test_clean_waits_past_sighup_escalation_for_hup_ignoring_shell() {
    let guard = spawn_etrs_with_cmd(
        &["--connect-timeout", "60", "--signal-timeout", "0"],
        "trap '' HUP; : > \"$XDG_STATE_HOME/hup_ready\"; exec sleep 30",
        &[],
    );
    // Synchronize on marker creation so `trap '' HUP` is active before --clean.
    let marker = guard.state_home.join("hup_ready");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        marker.exists(),
        "HUP-ignoring child did not signal readiness before --clean"
    );

    let clean_out = Command::new(etrs_bin())
        .arg("--clean")
        .env("XDG_STATE_HOME", &guard.state_home)
        .env("XDG_CONFIG_HOME", &guard.config_home)
        .output()
        .unwrap();
    assert!(clean_out.status.success());

    let stdout = String::from_utf8_lossy(&clean_out.stdout);
    assert!(
        stdout.contains("Terminated 1 disconnected session(s)"),
        "expected clean termination despite HUP-ignoring child (takes >1s), got: {stdout}"
    );
    assert!(
        !stdout.contains("still running"),
        "etrs --clean raced with hangup_child SIGHUP escalation: {stdout}"
    );
    assert!(!process_is_live_etrs(guard.pid));
    assert!(!guard.session_file().exists());
}

#[tokio::test]
async fn test_bulk_tcp_connection_auth_and_isolation() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let guard = spawn_etrs(&[], &["ETRCONNECTTIMEOUT:60", "ETRRECONNECTTIMEOUT:10"]);
    let cert = rustls::pki_types::CertificateDer::from(guard.cert.clone());
    let cli_cfg = quic::client_config(cert).unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], guard.port).into();

    let mut primary_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    primary_ep.set_default_client_config(cli_cfg.clone());

    // 1. Stray bulk_tcp=true before primary connects must be rejected without
    //    activating the session in the registry.
    {
        let mut stray_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        stray_ep.set_default_client_config(cli_cfg.clone());
        let stray_conn = stray_ep.connect(addr, "etr").unwrap().await.unwrap();
        let (mut s_tx, mut s_rx) = stray_conn.open_bi().await.unwrap();
        s_tx.write_all(&[TAG_CONTROL]).await.unwrap();
        let stray_open = Envelope {
            payload: Some(Payload::SessionOpen(SessionOpen {
                session_id: guard.session_id.to_vec(),
                passkey: guard.passkey.clone(),
                last_received_seq: Default::default(),
                reverse_forwards: vec![],
                gateway_ports: false,
                x11_enabled: false,
                x11_auth_proto: String::new(),
                x11_auth_cookie: vec![],
                bulk_tcp: true,
            })),
        };
        quic::write_msg(&mut s_tx, &stray_open).await.unwrap();
        let reply = quic::read_msg(&mut s_rx).await;
        assert!(
            !matches!(
                reply,
                Ok(Some(Envelope {
                    payload: Some(Payload::SessionAccept(_))
                }))
            ),
            "stray bulk_tcp connection before primary must not receive SessionAccept: {reply:?}"
        );
        let res = list_sessions_in(&guard.sessions_dir).unwrap();
        assert_eq!(res.sessions[0].state, SessionStatus::Waiting);
        drop((s_tx, s_rx, stray_conn));
        stray_ep.wait_idle().await;
    }

    // 2. Connect primary session and confirm supports_bulk_tcp=true.
    let primary_conn = primary_ep.connect(addr, "etr").unwrap().await.unwrap();
    let (mut ctrl_send, mut ctrl_recv) = primary_conn.open_bi().await.unwrap();
    ctrl_send.write_all(&[TAG_CONTROL]).await.unwrap();
    let open_primary = Envelope {
        payload: Some(Payload::SessionOpen(SessionOpen {
            session_id: guard.session_id.to_vec(),
            passkey: guard.passkey.clone(),
            last_received_seq: Default::default(),
            reverse_forwards: vec![],
            gateway_ports: false,
            x11_enabled: false,
            x11_auth_proto: String::new(),
            x11_auth_cookie: vec![],
            bulk_tcp: false,
        })),
    };
    quic::write_msg(&mut ctrl_send, &open_primary)
        .await
        .unwrap();
    let accept = quic::read_msg(&mut ctrl_recv).await.unwrap().unwrap();
    match accept.payload {
        Some(Payload::SessionAccept(sa)) => assert!(sa.supports_bulk_tcp),
        other => panic!("expected SessionAccept, got {other:?}"),
    }
    let (mut pty_send, _pty_recv) = primary_conn.open_bi().await.unwrap();
    pty_send.write_all(&[TAG_PTY]).await.unwrap();

    let mut connected_seen = false;
    for _ in 0..80 {
        let res = list_sessions_in(&guard.sessions_dir).unwrap();
        if let Some(rec) = res.sessions.first()
            && rec.state == SessionStatus::Connected
        {
            connected_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        connected_seen,
        "primary session did not transition to Connected"
    );

    // 3. Wrong passkey on bulk_tcp=true must be rejected while primary stays Connected.
    let mut bulk_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    bulk_ep.set_default_client_config(cli_cfg);
    {
        let bad_conn = bulk_ep.connect(addr, "etr").unwrap().await.unwrap();
        let (mut b_tx, mut b_rx) = bad_conn.open_bi().await.unwrap();
        b_tx.write_all(&[TAG_CONTROL]).await.unwrap();
        let bad_open = Envelope {
            payload: Some(Payload::SessionOpen(SessionOpen {
                session_id: guard.session_id.to_vec(),
                passkey: "wrong-passkey".to_string(),
                last_received_seq: Default::default(),
                reverse_forwards: vec![],
                gateway_ports: false,
                x11_enabled: false,
                x11_auth_proto: String::new(),
                x11_auth_cookie: vec![],
                bulk_tcp: true,
            })),
        };
        quic::write_msg(&mut b_tx, &bad_open).await.unwrap();
        let reply = quic::read_msg(&mut b_rx).await;
        assert!(
            !matches!(
                reply,
                Ok(Some(Envelope {
                    payload: Some(Payload::SessionAccept(_))
                }))
            ),
            "bad-passkey bulk connection must not receive SessionAccept: {reply:?}"
        );
        drop((b_tx, b_rx, bad_conn));
    }

    // 4. Authenticated bulk_tcp=true forwards TCP on the same UDP port, and
    //    dropping it leaves the primary session Connected and responsive.
    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = tcp_listener.local_addr().unwrap().port();
    let echo_task = tokio::spawn(async move {
        let (mut sock, _) = tcp_listener.accept().await.unwrap();
        let mut buf = [0u8; 32];
        let n = sock.read(&mut buf).await.unwrap();
        sock.write_all(&buf[..n]).await.unwrap();
        sock.shutdown().await.unwrap();
    });

    let bulk_conn = bulk_ep.connect(addr, "etr").unwrap().await.unwrap();
    let (mut b_ctrl_tx, mut b_ctrl_rx) = bulk_conn.open_bi().await.unwrap();
    b_ctrl_tx.write_all(&[TAG_CONTROL]).await.unwrap();
    let good_open = Envelope {
        payload: Some(Payload::SessionOpen(SessionOpen {
            session_id: guard.session_id.to_vec(),
            passkey: guard.passkey.clone(),
            last_received_seq: Default::default(),
            reverse_forwards: vec![],
            gateway_ports: false,
            x11_enabled: false,
            x11_auth_proto: String::new(),
            x11_auth_cookie: vec![],
            bulk_tcp: true,
        })),
    };
    quic::write_msg(&mut b_ctrl_tx, &good_open).await.unwrap();
    let b_accept = quic::read_msg(&mut b_ctrl_rx).await.unwrap().unwrap();
    assert!(matches!(
        b_accept.payload,
        Some(Payload::SessionAccept(SessionAccept {
            supports_bulk_tcp: true,
            ..
        }))
    ));

    let (mut fwd_tx, mut fwd_rx) = bulk_conn.open_bi().await.unwrap();
    fwd_tx.write_all(&[TAG_FORWARD]).await.unwrap();
    let so = Envelope {
        payload: Some(Payload::StreamOpen(StreamOpen {
            stream_id: 1,
            stream_type: StreamType::PortForward as i32,
            remote_host: "127.0.0.1".to_string(),
            remote_port: echo_port as u32,
            forward_proto: ForwardProto::Tcp as i32,
        })),
    };
    quic::write_msg(&mut fwd_tx, &so).await.unwrap();
    fwd_tx.write_all(b"hello bulk").await.unwrap();

    let mut echoed = [0u8; 10];
    fwd_rx.read_exact(&mut echoed).await.unwrap();
    assert_eq!(&echoed, b"hello bulk");
    fwd_tx.finish().unwrap();
    echo_task.await.unwrap();

    // Abruptly close bulk connection: primary must stay Connected and healthy.
    bulk_conn.close(quinn::VarInt::from_u32(0), b"bulk drop");
    drop((fwd_tx, fwd_rx, b_ctrl_tx, b_ctrl_rx, bulk_conn));
    bulk_ep.wait_idle().await;
    tokio::time::sleep(Duration::from_millis(250)).await;

    let res = list_sessions_in(&guard.sessions_dir).unwrap();
    assert_eq!(
        res.sessions[0].state,
        SessionStatus::Connected,
        "dropping bulk TCP connection must not mark primary session Disconnected"
    );

    let hb = Envelope {
        payload: Some(Payload::Heartbeat(Heartbeat::default())),
    };
    quic::write_msg(&mut ctrl_send, &hb).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(process_is_live_etrs(guard.pid));

    // Clean Disconnect on primary tears down etrs promptly.
    // Poll asynchronously so quinn's single-threaded ConnectionDriver can flush
    // the Disconnect packet before etrs exit is checked.
    let disc = Envelope {
        payload: Some(Payload::Disconnect(Disconnect {})),
    };
    quic::write_msg(&mut ctrl_send, &disc).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let exited = loop {
        if !process_is_live_etrs(guard.pid) && !guard.session_file().exists() {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(exited, "primary Disconnect should terminate etrs");
    drop((ctrl_send, ctrl_recv, pty_send, _pty_recv, primary_conn));
    primary_ep.wait_idle().await;
}

#[tokio::test]
async fn test_primary_reconnect_supersedes_live_primary() {
    let guard = spawn_etrs(&[], &["ETRCONNECTTIMEOUT:30", "ETRRECONNECTTIMEOUT:30"]);
    let cert = rustls::pki_types::CertificateDer::from(guard.cert.clone());
    let cli_cfg = quic::client_config(cert).unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], guard.port).into();

    let mut ep1 = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep1.set_default_client_config(cli_cfg.clone());
    let primary_1 = ep1.connect(addr, "etr").unwrap().await.unwrap();
    let (mut c1_tx, mut c1_rx) = primary_1.open_bi().await.unwrap();
    c1_tx.write_all(&[TAG_CONTROL]).await.unwrap();
    let open_primary = |bulk_tcp| Envelope {
        payload: Some(Payload::SessionOpen(SessionOpen {
            session_id: guard.session_id.to_vec(),
            passkey: guard.passkey.clone(),
            last_received_seq: Default::default(),
            reverse_forwards: vec![],
            gateway_ports: false,
            x11_enabled: false,
            x11_auth_proto: String::new(),
            x11_auth_cookie: vec![],
            bulk_tcp,
        })),
    };
    quic::write_msg(&mut c1_tx, &open_primary(false))
        .await
        .unwrap();
    let accept_1 = quic::read_msg(&mut c1_rx).await.unwrap().unwrap();
    assert!(matches!(
        accept_1.payload,
        Some(Payload::SessionAccept(SessionAccept {
            supports_bulk_tcp: true,
            ..
        }))
    ));
    let (mut pty1_tx, _pty1_rx) = primary_1.open_bi().await.unwrap();
    pty1_tx.write_all(&[TAG_PTY]).await.unwrap();

    let mut connected_seen = false;
    for _ in 0..80 {
        let res = list_sessions_in(&guard.sessions_dir).unwrap();
        if let Some(rec) = res.sessions.first()
            && rec.state == SessionStatus::Connected
        {
            connected_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        connected_seen,
        "initial primary session did not reach Connected"
    );

    // Attach an auxiliary bulk-TCP connection while primary_1 is still open.
    let mut bulk_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    bulk_ep.set_default_client_config(cli_cfg.clone());
    let bulk_1 = bulk_ep.connect(addr, "etr").unwrap().await.unwrap();
    let (mut b_tx, mut b_rx) = bulk_1.open_bi().await.unwrap();
    b_tx.write_all(&[TAG_CONTROL]).await.unwrap();
    quic::write_msg(&mut b_tx, &open_primary(true))
        .await
        .unwrap();
    let b_accept = quic::read_msg(&mut b_rx).await.unwrap().unwrap();
    assert!(matches!(
        b_accept.payload,
        Some(Payload::SessionAccept(SessionAccept {
            supports_bulk_tcp: true,
            ..
        }))
    ));

    // Reconnect with a new primary (bulk_tcp=false) BEFORE primary_1 closes.
    // etrs must preempt primary_1 (and bulk_1) rather than rejecting with code 3.
    let mut ep2 = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep2.set_default_client_config(cli_cfg);
    let primary_2 = ep2.connect(addr, "etr").unwrap().await.unwrap();
    let (mut c2_tx, mut c2_rx) = primary_2.open_bi().await.unwrap();
    c2_tx.write_all(&[TAG_CONTROL]).await.unwrap();
    quic::write_msg(&mut c2_tx, &open_primary(false))
        .await
        .unwrap();
    let accept_2 = tokio::time::timeout(Duration::from_secs(5), quic::read_msg(&mut c2_rx))
        .await
        .expect("reconnecting primary should receive SessionAccept without idle-timeout stall")
        .unwrap()
        .unwrap();
    assert!(matches!(
        accept_2.payload,
        Some(Payload::SessionAccept(SessionAccept {
            supports_bulk_tcp: true,
            ..
        }))
    ));
    let (mut pty2_tx, _pty2_rx) = primary_2.open_bi().await.unwrap();
    pty2_tx.write_all(&[TAG_PTY]).await.unwrap();

    // Verify both the superseded primary and its auxiliary bulk connection close promptly.
    assert!(
        tokio::time::timeout(Duration::from_secs(5), primary_1.closed())
            .await
            .is_ok(),
        "superseded primary_1 should close promptly on reconnect handoff"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(5), bulk_1.closed())
            .await
            .is_ok(),
        "stale bulk_1 should close promptly when primary_1 is superseded"
    );
    drop((c1_tx, c1_rx, pty1_tx, _pty1_rx, primary_1));
    drop((b_tx, b_rx, bulk_1));
    ep1.wait_idle().await;
    bulk_ep.wait_idle().await;

    let res = list_sessions_in(&guard.sessions_dir).unwrap();
    assert_eq!(res.sessions[0].state, SessionStatus::Connected);

    let hb = Envelope {
        payload: Some(Payload::Heartbeat(Heartbeat::default())),
    };
    quic::write_msg(&mut c2_tx, &hb).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(process_is_live_etrs(guard.pid));

    // Clean Disconnect on primary_2 terminates etrs cleanly.
    let disc = Envelope {
        payload: Some(Payload::Disconnect(Disconnect {})),
    };
    quic::write_msg(&mut c2_tx, &disc).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let exited = loop {
        if !process_is_live_etrs(guard.pid) && !guard.session_file().exists() {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(exited, "Disconnect on new primary should terminate etrs");
    drop((c2_tx, c2_rx, pty2_tx, _pty2_rx, primary_2));
    ep2.wait_idle().await;
}

async fn connect_and_drain_pty_on_exit(
    guard: &DaemonGuard,
    trigger_input: Option<(&str, &[u8])>,
) -> String {
    let cert = rustls::pki_types::CertificateDer::from(guard.cert.clone());
    let cli_cfg = quic::client_config(cert).unwrap();
    let addr: SocketAddr = ([127, 0, 0, 1], guard.port).into();

    let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    ep.set_default_client_config(cli_cfg);
    let conn = ep.connect(addr, "etr").unwrap().await.unwrap();

    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await.unwrap();
    ctrl_send.write_all(&[TAG_CONTROL]).await.unwrap();
    let open = Envelope {
        payload: Some(Payload::SessionOpen(SessionOpen {
            session_id: guard.session_id.to_vec(),
            passkey: guard.passkey.clone(),
            last_received_seq: Default::default(),
            reverse_forwards: vec![],
            gateway_ports: false,
            x11_enabled: false,
            x11_auth_proto: String::new(),
            x11_auth_cookie: vec![],
            bulk_tcp: false,
        })),
    };
    quic::write_msg(&mut ctrl_send, &open).await.unwrap();
    let accept = quic::read_msg(&mut ctrl_recv).await.unwrap().unwrap();
    assert!(matches!(accept.payload, Some(Payload::SessionAccept(_))));

    let (mut pty_send, mut pty_recv) = conn.open_bi().await.unwrap();
    pty_send.write_all(&[TAG_PTY]).await.unwrap();

    let mut out = Vec::new();
    let mut triggered = false;
    let read_fut = async {
        while let Some((_seq, data)) = quic::read_pty_chunk(&mut pty_recv).await.unwrap() {
            out.extend_from_slice(&data);
            if !triggered
                && let Some((wait_marker, payload)) = trigger_input
                && String::from_utf8_lossy(&out).contains(wait_marker)
            {
                quic::write_pty_chunk(&mut pty_send, 0, payload)
                    .await
                    .unwrap();
                triggered = true;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), read_fut)
        .await
        .expect("server should close PTY stream cleanly after command exit");
    if trigger_input.is_some() {
        assert!(
            triggered,
            "PTY did not emit expected trigger marker before close: {:?}",
            String::from_utf8_lossy(&out)
        );
    }

    // Control stream must deliver `Disconnect` after Stream 2 FIN.
    let disc_env = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match quic::read_msg(&mut ctrl_recv).await.unwrap() {
                Some(env) if matches!(env.payload, Some(Payload::Disconnect(_))) => break env,
                Some(env) if matches!(env.payload, Some(Payload::Heartbeat(_))) => continue,
                other => panic!("expected Disconnect on control stream, got {other:?}"),
            }
        }
    })
    .await
    .expect("timed out waiting for server Disconnect");
    assert!(matches!(disc_env.payload, Some(Payload::Disconnect(_))));

    conn.close(quinn::VarInt::from_u32(0), b"session ended");
    drop((ctrl_send, ctrl_recv, pty_send, pty_recv, conn));
    ep.wait_idle().await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let exited = loop {
        if !process_is_live_etrs(guard.pid) && !guard.session_file().exists() {
            break true;
        }
        if tokio::time::Instant::now() >= deadline {
            break false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(
        exited,
        "etrs should exit cleanly after flushing command output"
    );

    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::test]
async fn test_fast_exit_command_flushes_pty_before_disconnect() {
    let guard = spawn_etrs_with_cmd(&[], "printf 'FAST_EXIT_LINE_1\\nFAST_EXIT_LINE_2\\n'", &[]);
    // Guarantee the child command exits before the client establishes QUIC.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let text = connect_and_drain_pty_on_exit(&guard, None).await;
    assert!(
        text.contains("FAST_EXIT_LINE_1") && text.contains("FAST_EXIT_LINE_2"),
        "expected both output lines in flushed PTY replay, got: {text:?}"
    );
}

#[tokio::test]
async fn test_active_session_shell_exit_flushes_final_output_before_disconnect() {
    let guard = spawn_etrs_with_cmd(
        &[],
        "printf 'READY\\n'; read line && printf 'LIVE_EXIT_OUTPUT\\n'",
        &[],
    );
    let text = connect_and_drain_pty_on_exit(&guard, Some(("READY", b"go\n"))).await;
    assert!(
        text.contains("LIVE_EXIT_OUTPUT"),
        "expected live-exit command output before Disconnect, got: {text:?}"
    );
}
