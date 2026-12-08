// SPDX-License-Identifier: GPL-3.0-or-later
//
// etrs only runs on Unix (Linux/macOS): it daemonizes itself via fork/setsid and
// uses Unix domain sockets for X11 forwarding. On Windows, main() parses the CLI
// (so `--completions`/`--help` still work) but refuses to actually run a session;
// use the Windows `etr` client to connect to an `etrs` running on a Unix host.
#![cfg_attr(windows, allow(dead_code))]
use clap::{ArgAction, CommandFactory, Parser, ValueEnum};
use clap_complete::Shell;
use clap_complete_nushell::Nushell;
#[cfg(unix)]
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{self};
#[cfg(unix)]
use std::io::{Read, Write};
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Condvar;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};

use etr::addrfam::AddrPref;
use etr::config::Config;
#[cfg(unix)]
use etr::login;
#[cfg(unix)]
use etr::protocol::{Disconnect, SessionAccept};
use etr::protocol::{Envelope, ForwardProto, Payload, StreamOpen, UdpDatagram};
use etr::quic::{self, TAG_FORWARD};
#[cfg(unix)]
use etr::quic::{TAG_CONTROL, TAG_PTY};
use etr::session::SessionState;

static VERBOSITY: std::sync::OnceLock<u8> = std::sync::OnceLock::new();

fn verbosity() -> u8 {
    *VERBOSITY.get().unwrap_or(&0)
}

/// Which IP family to try first when resolving the targets of `-L` forwards.
///
/// Set once during startup from the client's `ETRPREFER:` bootstrap line, or
/// failing that from this server's own `-4`/`-6` flag or `[server]
/// address_family`.  Stored as a process-wide `OnceLock` rather than threaded
/// through `run_session` → `handle_connection` → `serve_*_forward`, mirroring
/// [`VERBOSITY`]: it is a start-up setting that never changes and is needed five
/// call levels down.
static ADDR_PREF: std::sync::OnceLock<AddrPref> = std::sync::OnceLock::new();

/// The effective address-family preference for forward-target resolution.
fn addr_pref() -> AddrPref {
    *ADDR_PREF.get().unwrap_or(&AddrPref::Auto)
}

macro_rules! vlog {
    ($level:expr, $($arg:tt)*) => {
        if verbosity() >= $level { eprintln!($($arg)*); }
    };
}

/// Default reconnect window in seconds after an authenticated client disconnects
/// (96 hours / 4 days).  `0` disables the timeout (stay alive forever).
const DEFAULT_RECONNECT_TIMEOUT_SECS: u64 = 345_600;

/// Default initial connect timeout in seconds while waiting for the client's
/// first authenticated QUIC connection after SSH bootstrap.  `0` disables it.
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 60;

/// Default minimum seconds a session must be disconnected before `SIGUSR1`
/// terminates it.
const DEFAULT_SIGNAL_TIMEOUT_SECS: u64 = 0;

#[derive(Parser)]
#[command(
    name = "etrs",
    version = env!("CARGO_PKG_VERSION"),
    about = "Eternal Terminal Server — started per-session by etr via SSH"
)]
struct Cli {
    /// QUIC port to bind (0 = random)
    #[arg(short, long, default_value = "0")]
    port: u16,

    /// IP address to bind (default: [::], which serves IPv4 too on a
    /// dual-stack kernel; -4 changes the default to 0.0.0.0)
    #[arg(short, long)]
    bind: Option<String>,

    /// Verbosity: -v session events, -vv QUIC details, -vvv stream trace
    #[arg(short = 'v', action = ArgAction::Count)]
    verbose: u8,

    /// Prefer IPv4: bind 0.0.0.0 by default, and try IPv4 first when resolving
    /// the targets of -L forwards. Overridden per-session by a client's own -4/-6.
    #[arg(short = '4', long, conflicts_with = "prefer_ipv6")]
    prefer_ipv4: bool,

    /// Prefer IPv6: try IPv6 first when resolving the targets of -L forwards.
    /// The default bind is already the dual-stack [::].
    #[arg(short = '6', long, conflicts_with = "prefer_ipv4")]
    prefer_ipv6: bool,

    /// Path to the server log file (default: $XDG_STATE_HOME/etr/etrs.log)
    #[arg(long, value_name = "PATH")]
    log_path: Option<std::path::PathBuf>,

    /// How long (seconds) to keep a session alive while the client is
    /// disconnected (0 = stay alive forever). Override via client flag/config,
    /// ETR_SERVER_NETWORK_TMOUT, or [server] reconnect_timeout.
    /// Default: 345600 (96h / 4 days).
    #[arg(long, value_name = "SECS")]
    reconnect_timeout: Option<u64>,

    /// How long (seconds) to wait for the client's first authenticated QUIC
    /// connection after SSH bootstrap (0 = stay alive forever). Override via
    /// client flag/config, ETR_SERVER_CONNECT_TMOUT, or [server] connect_timeout.
    /// Default: 60.
    #[arg(long, value_name = "SECS")]
    connect_timeout: Option<u64>,

    /// Minimum seconds a session must be disconnected before SIGUSR1 terminates
    /// it (connected sessions always ignore SIGUSR1). Override via
    /// ETR_SERVER_SIGNAL_TMOUT or [server] signal_timeout. Default: 0.
    #[arg(long, value_name = "SECS")]
    signal_timeout: Option<u64>,

    /// List running etrs sessions and their state, then exit
    #[arg(long, conflicts_with = "clean")]
    list: bool,

    /// Terminate disconnected/waiting etrs sessions via SIGUSR1, then exit
    #[arg(long, conflicts_with = "list")]
    clean: bool,

    /// With --clean, only terminate sessions disconnected/waiting for at least SECS
    #[arg(long, value_name = "SECS", requires = "clean")]
    older_than: Option<u64>,

    /// Generate shell completions for the specified shell
    #[arg(long, value_enum, value_name = "SHELL")]
    completions: Option<ShellChoice>,
}

#[derive(ValueEnum, Debug, Clone, Copy)]
enum ShellChoice {
    Bash,
    Elvish,
    Fish,
    PowerShell,
    Zsh,
    Nushell,
}

/// One line of the SSH bootstrap stream after the `SESSION_ID/PASSKEY/TERM` header.
///
/// Unrecognised `ETR*:` prefixes fall through to [`BootstrapLine::Env`] exactly as
/// they did before this enum existed — a line without an `=` is then dropped
/// downstream, which is what keeps a newer client's extra lines harmless here.
#[derive(Debug, PartialEq, Eq)]
enum BootstrapLine {
    /// A `KEY=VALUE` environment entry (or anything unrecognised).
    Env(String),
    /// `ETRCMD:<command>` — run this instead of an interactive shell.
    Command(String),
    /// `ETRX11:…` — the client asked for X11 forwarding.
    X11,
    /// `ETRPREFER:<4|6>` — the client's `-4`/`-6` address-family preference.
    Prefer(AddrPref),
    /// `ETRRECONNECTTIMEOUT:<secs>` — client's requested reconnect timeout (`0` = forever).
    ReconnectTimeout(Option<u64>),
    /// `ETRCONNECTTIMEOUT:<secs>` — client's requested initial connect timeout (`0` = forever).
    ConnectTimeout(Option<u64>),
}

/// Classify one bootstrap line.  Shared by [`run_server`] and its tests so the
/// tests exercise the shipped parser rather than a copy of it.
fn parse_bootstrap_line(line: &str) -> BootstrapLine {
    if let Some(cmd) = line.strip_prefix("ETRCMD:") {
        BootstrapLine::Command(cmd.to_string())
    } else if line.starts_with("ETRX11:") {
        BootstrapLine::X11
    } else if let Some(v) = line.strip_prefix("ETRPREFER:") {
        BootstrapLine::Prefer(AddrPref::from_wire(v))
    } else if let Some(v) = line.strip_prefix("ETRRECONNECTTIMEOUT:") {
        BootstrapLine::ReconnectTimeout(v.trim().parse().ok())
    } else if let Some(v) = line.strip_prefix("ETRCONNECTTIMEOUT:") {
        BootstrapLine::ConnectTimeout(v.trim().parse().ok())
    } else {
        BootstrapLine::Env(line.to_string())
    }
}

/// The address `etrs` binds: `-b` when given, otherwise a default chosen by the
/// address-family preference.
///
/// `-4` narrows the default to `0.0.0.0` because a single wildcard bind cannot
/// express "prefer IPv4"; every other case keeps `[::]`, which already accepts
/// IPv4 clients on a dual-stack kernel.  An explicit `-b` always wins — the flag
/// supplies a default, it does not override one.
fn effective_bind_ip(explicit: Option<&str>, pref: AddrPref) -> String {
    match explicit {
        Some(b) => b.to_string(),
        None if pref == AddrPref::Ipv4 => "0.0.0.0".to_string(),
        None => "[::]".to_string(),
    }
}

/// Resolve a timeout in seconds using the documented precedence:
/// server CLI flag > client bootstrap override > env var > `config.toml` > built-in default.
fn resolve_timeout_secs(
    cli_val: Option<u64>,
    client_val: Option<u64>,
    env_val: Option<&str>,
    cfg_val: Option<u64>,
    default_secs: u64,
) -> u64 {
    cli_val
        .or(client_val)
        .or_else(|| env_val.and_then(|v| v.trim().parse().ok()))
        .or(cfg_val)
        .unwrap_or(default_secs)
}

/// Convert a timeout in seconds into an optional `Duration`, treating `0` as
/// infinite (`None`).
fn timeout_from_secs(secs: u64) -> Option<Duration> {
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(secs))
    }
}

/// Resolve the `SIGUSR1` disconnected grace period (seconds) using:
/// CLI flag > `ETR_SERVER_SIGNAL_TMOUT` env var > `[server] signal_timeout` > 0 s.
fn resolve_signal_timeout(
    cli_val: Option<u64>,
    env_val: Option<&str>,
    cfg_val: Option<u64>,
) -> Duration {
    Duration::from_secs(
        cli_val
            .or_else(|| env_val.and_then(|v| v.trim().parse().ok()))
            .or(cfg_val)
            .unwrap_or(DEFAULT_SIGNAL_TIMEOUT_SECS),
    )
}

/// Raw timeout inputs collected before reading the client bootstrap stream.
struct TimeoutInputs {
    cli_reconnect: Option<u64>,
    env_reconnect: Option<String>,
    cfg_reconnect: Option<u64>,
    cli_connect: Option<u64>,
    env_connect: Option<String>,
    cfg_connect: Option<u64>,
    signal_timeout: Duration,
}

/// Check whether a `KEY=VALUE` environment variable supplied during SSH bootstrap is safe to
/// apply to the spawned shell.
///
/// Rejects strings containing control characters (`\n`, `\r`, `\0`) and blocks dynamic-linker /
/// non-interactive shell startup hijacking variables (`LD_PRELOAD`, `LD_LIBRARY_PATH`,
/// `LD_AUDIT`, `DYLD_INSERT_LIBRARIES`, `BASH_ENV`, `ENV`).
fn is_safe_client_env_var(kv: &str) -> bool {
    if kv.contains(['\n', '\r', '\0']) {
        return false;
    }
    let Some((key, _)) = kv.split_once('=') else {
        return false;
    };
    if key.is_empty() {
        return false;
    }
    const BLOCKED_ENV_KEYS: &[&str] = &[
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "LD_AUDIT",
        "LD_DYNAMIC_WEAK",
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "DYLD_FRAMEWORK_PATH",
        "BASH_ENV",
        "ENV",
    ];
    !BLOCKED_ENV_KEYS
        .iter()
        .any(|blocked| key.eq_ignore_ascii_case(blocked))
}

fn main() -> io::Result<()> {
    let cli = Cli::parse();
    let _ = VERBOSITY.set(cli.verbose);

    if let Some(shell) = cli.completions {
        let mut cmd = Cli::command();
        match shell {
            ShellChoice::Bash => {
                clap_complete::generate(Shell::Bash, &mut cmd, "etrs", &mut io::stdout())
            }
            ShellChoice::Elvish => {
                clap_complete::generate(Shell::Elvish, &mut cmd, "etrs", &mut io::stdout())
            }
            ShellChoice::Fish => {
                clap_complete::generate(Shell::Fish, &mut cmd, "etrs", &mut io::stdout())
            }
            ShellChoice::PowerShell => {
                clap_complete::generate(Shell::PowerShell, &mut cmd, "etrs", &mut io::stdout())
            }
            ShellChoice::Zsh => {
                clap_complete::generate(Shell::Zsh, &mut cmd, "etrs", &mut io::stdout())
            }
            ShellChoice::Nushell => {
                clap_complete::generate(Nushell, &mut cmd, "etrs", &mut io::stdout())
            }
        }
        return Ok(());
    }

    if cli.list {
        return cmd_list_sessions();
    }
    if cli.clean {
        return cmd_clean_sessions(cli.older_than.unwrap_or(0));
    }

    let cfg = Config::load();

    let timeouts = TimeoutInputs {
        cli_reconnect: cli.reconnect_timeout,
        env_reconnect: std::env::var("ETR_SERVER_NETWORK_TMOUT").ok(),
        cfg_reconnect: cfg.server.reconnect_timeout,
        cli_connect: cli.connect_timeout,
        env_connect: std::env::var("ETR_SERVER_CONNECT_TMOUT").ok(),
        cfg_connect: cfg.server.connect_timeout,
        signal_timeout: resolve_signal_timeout(
            cli.signal_timeout,
            std::env::var("ETR_SERVER_SIGNAL_TMOUT").ok().as_deref(),
            cfg.server.signal_timeout,
        ),
    };

    // This server's own preference: CLI flags win over [server] address_family.
    // A connecting client's `ETRPREFER:` line overrides it for forward targets
    // only — the bind address is this host's business.
    let own_pref = AddrPref::from_flags(cli.prefer_ipv4, cli.prefer_ipv6)
        .or(AddrPref::from_config(cfg.server.address_family.as_deref()));

    run_server(cli, timeouts, own_pref)
}

#[cfg(unix)]
fn cmd_list_sessions() -> io::Result<()> {
    use etr::sessions::{format_session_table, list_sessions_in, now_unix_secs, sessions_dir};

    let res = list_sessions_in(&sessions_dir())?;
    if res.sessions.is_empty() {
        if res.pruned_stale > 0 {
            println!(
                "No active etrs sessions (pruned {} stale record(s)).",
                res.pruned_stale
            );
        } else {
            println!("No active etrs sessions.");
        }
        return Ok(());
    }

    let now = now_unix_secs();
    print!("{}", format_session_table(&res.sessions, now));
    if res.pruned_stale > 0 {
        println!("(pruned {} stale record(s))", res.pruned_stale);
    }
    Ok(())
}

#[cfg(not(unix))]
fn cmd_list_sessions() -> io::Result<()> {
    eprintln!(
        "etrs (the etr server) only runs on Unix (Linux/macOS): session management is \
         not supported on Windows."
    );
    std::process::exit(1);
}

#[cfg(unix)]
fn cmd_clean_sessions(older_than_secs: u64) -> io::Result<()> {
    use etr::sessions::{clean_sessions_in, sessions_dir};

    let report = clean_sessions_in(&sessions_dir(), older_than_secs)?;
    if report.signalled.is_empty() {
        println!(
            "No disconnected etrs sessions eligible for cleanup \
             (connected: {}, recent: {}, pruned stale: {}).",
            report.skipped_connected, report.skipped_recent, report.pruned_stale
        );
        return Ok(());
    }

    if !report.exited.is_empty() {
        let pids: Vec<String> = report.exited.iter().map(u32::to_string).collect();
        println!(
            "Terminated {} disconnected session(s): {}",
            report.exited.len(),
            pids.join(", ")
        );
    }
    if !report.still_running.is_empty() {
        let pids: Vec<String> = report.still_running.iter().map(u32::to_string).collect();
        println!(
            "Signalled {} session(s) still running (signal_timeout or reconnected): {}",
            report.still_running.len(),
            pids.join(", ")
        );
    }
    if report.skipped_connected > 0 || report.skipped_recent > 0 || report.pruned_stale > 0 {
        println!(
            "Skipped connected: {}, skipped recent: {}, pruned stale: {}.",
            report.skipped_connected, report.skipped_recent, report.pruned_stale
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn cmd_clean_sessions(_older_than_secs: u64) -> io::Result<()> {
    eprintln!(
        "etrs (the etr server) only runs on Unix (Linux/macOS): session management is \
         not supported on Windows."
    );
    std::process::exit(1);
}

#[cfg(not(unix))]
fn run_server(_cli: Cli, _timeouts: TimeoutInputs, _own_pref: AddrPref) -> io::Result<()> {
    eprintln!(
        "etrs (the etr server) only runs on Unix (Linux/macOS): it relies on \
         fork/setsid and Unix domain sockets for X11 forwarding. Run etrs on the \
         remote Unix host and connect to it with the etr client over SSH."
    );
    std::process::exit(1);
}

#[cfg(unix)]
fn run_server(cli: Cli, timeouts: TimeoutInputs, own_pref: AddrPref) -> io::Result<()> {
    // Read session bootstrap line from SSH stdin: SESSION_ID_HEX/PASSKEY/TERM
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let input = input.trim();
    let parts: Vec<&str> = input.split('/').collect();
    if parts.len() < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected SESSION_ID_HEX/PASSKEY/TERM on stdin",
        ));
    }
    let session_id = hex_decode(parts[0])
        .and_then(|b| <[u8; 16]>::try_from(b).ok())
        .ok_or_else(|| io::Error::other("invalid session_id hex"))?;
    let passkey = parts[1].to_string();
    let term = parts[2].to_string();

    // Read any extra KEY=VALUE lines the client wrote after the first line.
    // A line prefixed with "ETRCMD:" carries the remote command to run instead
    // of an interactive shell.  Old clients close stdin immediately (zero iters).
    let mut extra_env: Vec<String> = Vec::new();
    let mut remote_command: Option<String> = None;
    let mut x11_enabled = false;
    let mut client_pref = AddrPref::Auto;
    let mut client_reconnect_timeout: Option<u64> = None;
    let mut client_connect_timeout: Option<u64> = None;
    {
        use std::io::BufRead;
        let stdin = io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) if l.is_empty() => break,
                Ok(l) => match parse_bootstrap_line(&l) {
                    BootstrapLine::Command(cmd) => remote_command = Some(cmd),
                    BootstrapLine::X11 => x11_enabled = true,
                    BootstrapLine::Prefer(p) => client_pref = p,
                    BootstrapLine::ReconnectTimeout(v) => {
                        if let Some(secs) = v {
                            client_reconnect_timeout = Some(secs);
                        }
                    }
                    BootstrapLine::ConnectTimeout(v) => {
                        if let Some(secs) = v {
                            client_connect_timeout = Some(secs);
                        }
                    }
                    BootstrapLine::Env(kv) => extra_env.push(kv),
                },
                Err(_) => break,
            }
        }
    }

    let reconnect_timeout_secs = resolve_timeout_secs(
        timeouts.cli_reconnect,
        client_reconnect_timeout,
        timeouts.env_reconnect.as_deref(),
        timeouts.cfg_reconnect,
        DEFAULT_RECONNECT_TIMEOUT_SECS,
    );
    let connect_timeout_secs = resolve_timeout_secs(
        timeouts.cli_connect,
        client_connect_timeout,
        timeouts.env_connect.as_deref(),
        timeouts.cfg_connect,
        DEFAULT_CONNECT_TIMEOUT_SECS,
    );
    let signal_timeout = timeouts.signal_timeout;

    // The client's -4/-6 governs how this server resolves the targets of that
    // session's -L forwards; without one, this server's own flag applies.  Set
    // before the fork so both processes agree.
    let _ = ADDR_PREF.set(client_pref.or(own_pref));

    // Generate ephemeral self-signed QUIC certificate.
    let (cert, key) = quic::generate_self_signed_cert();
    let cert_hex = hex_encode(cert.as_ref());

    // quinn::Endpoint requires a tokio runtime, so we can't create it before
    // forking.  Instead, open a pipe: the child creates the endpoint (getting
    // an OS-assigned port), writes the port back to the parent, then the parent
    // prints "PORT <n> CERT <hex>" to SSH stdout and exits.
    let (owned_r, owned_w) = nix::unistd::pipe().map_err(|e| io::Error::other(e.to_string()))?;

    // Fork: parent waits for port from child; child runs the tokio session.
    use nix::unistd::{ForkResult, fork, setsid};
    // SAFETY: `fork()` is called while the process is still single-threaded (before the
    // multi-threaded Tokio runtime is constructed below).
    match unsafe { fork() }.map_err(|e| io::Error::other(e.to_string()))? {
        ForkResult::Parent { .. } => {
            // Close write end; read the 2-byte port the child sends.
            drop(owned_w);
            let mut port_bytes = [0u8; 2];
            let mut reader = std::fs::File::from(owned_r);
            reader.read_exact(&mut port_bytes)?;
            let actual_port = u16::from_be_bytes(port_bytes);
            println!("PORT {actual_port} CERT {cert_hex}");
            io::stdout().flush()?;
            return Ok(());
        }
        ForkResult::Child => {
            // Close read end; we'll write the port after binding.
            drop(owned_r);
            setsid().ok();
        }
    }

    // Child: build the Tokio runtime, create the quinn endpoint, send port to
    // parent, then detach stdio and run the session.
    let bind_str = format!(
        "{}:{}",
        effective_bind_ip(cli.bind.as_deref(), own_pref),
        cli.port
    );
    let bind_addr: std::net::SocketAddr = bind_str
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{e}")))?;

    let log_path = cli.log_path.clone().unwrap_or_else(session_log_path);

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let server_cfg = quic::server_config(cert, key).map_err(io::Error::other)?;
            let endpoint =
                quinn::Endpoint::server(server_cfg, bind_addr).map_err(io::Error::other)?;
            let actual_port = endpoint.local_addr()?.port();

            // Send port to parent (2 bytes big-endian), then close the pipe.
            let port_bytes = actual_port.to_be_bytes();
            let mut writer = std::fs::File::from(owned_w);
            writer.write_all(&port_bytes)?;
            drop(writer); // closes write end of pipe

            detach_stdio(&log_path)?;
            run_session(
                endpoint,
                session_id,
                passkey,
                term,
                reconnect_timeout_secs,
                connect_timeout_secs,
                signal_timeout,
                extra_env,
                remote_command,
                x11_enabled,
            )
            .await
        })
}

#[cfg(unix)]
fn open_private_server_log(log_path: &std::path::Path) -> io::Result<std::fs::File> {
    etr::config::open_private_log_file(log_path)
}

#[cfg(unix)]
fn detach_stdio(log_path: &std::path::Path) -> io::Result<()> {
    use nix::unistd::{dup2_stderr, dup2_stdin, dup2_stdout};

    let null_file = std::fs::File::open("/dev/null").ok();
    let log_file = open_private_server_log(log_path).ok();

    if let Some(ref f) = null_file {
        dup2_stdin(f).ok();
        dup2_stdout(f).ok();
    }
    let stderr_src = log_file.as_ref().or(null_file.as_ref());
    if let Some(f) = stderr_src {
        dup2_stderr(f).ok();
    }
    Ok(())
}

fn session_log_path() -> std::path::PathBuf {
    etr::config::state_dir().join("etrs.log")
}

/// Drain any queued signal notifications without blocking so a `SIGUSR1`
/// delivered while connected cannot linger and kill the session after disconnect.
#[cfg(unix)]
async fn drain_signal(sig: &mut tokio::signal::unix::Signal) {
    use std::task::Poll;
    while std::future::poll_fn(|cx| match sig.poll_recv(cx) {
        Poll::Ready(Some(())) => Poll::Ready(true),
        Poll::Ready(None) | Poll::Pending => Poll::Ready(false),
    })
    .await
    {}
}

/// Wait for an incoming QUIC connection, optionally bounded by `timeout`.
#[cfg(unix)]
async fn accept_with_optional_timeout(
    endpoint: &quinn::Endpoint,
    timeout: Option<Duration>,
) -> Result<Option<quinn::Incoming>, tokio::time::error::Elapsed> {
    match timeout {
        Some(dur) => tokio::time::timeout(dur, endpoint.accept()).await,
        None => Ok(endpoint.accept().await),
    }
}

/// An authenticated replacement primary QUIC connection accepted while an
/// earlier primary connection was still live.
#[cfg(unix)]
struct PreemptedPrimary {
    conn: quinn::Connection,
    ctrl_send: quinn::SendStream,
    ctrl_recv: quinn::RecvStream,
    session_open: etr::protocol::SessionOpen,
}

/// How [`handle_connection`] receives the primary QUIC connection for an
/// iteration of [`run_session`].
#[cfg(unix)]
enum PrimaryInput {
    Fresh(quinn::Connection),
    Preempted(Box<PreemptedPrimary>),
}

#[cfg(unix)]
impl PrimaryInput {
    fn conn(&self) -> &quinn::Connection {
        match self {
            Self::Fresh(conn) => conn,
            Self::Preempted(p) => &p.conn,
        }
    }
}

/// Outcome of a single accepted QUIC connection handled by [`handle_connection`].
#[cfg(unix)]
struct ConnectionOutcome {
    authenticated: bool,
    clean_disconnect: bool,
    preempted: Option<PreemptedPrimary>,
}

/// Close the handoff receiver and reject/close all pending replacement
/// primaries cleanly during session teardown or signal shutdown.
#[cfg(unix)]
fn close_preempt_queue(
    already: Option<PreemptedPrimary>,
    rx: &mut mpsc::Receiver<PreemptedPrimary>,
    reason: &[u8],
) {
    rx.close();
    if let Some(p) = already {
        p.conn.close(quinn::VarInt::from_u32(0), reason);
    }
    while let Ok(p) = rx.try_recv() {
        p.conn.close(quinn::VarInt::from_u32(0), reason);
    }
}

/// Close the handoff receiver before draining so no later `try_send` can race
/// past teardown, returning at most one replacement primary and closing any
/// surplus with close code `3`.
#[cfg(unix)]
fn take_preempt_handoff(
    already: Option<PreemptedPrimary>,
    rx: &mut mpsc::Receiver<PreemptedPrimary>,
) -> Option<PreemptedPrimary> {
    rx.close();
    let picked = already.or_else(|| rx.try_recv().ok());
    while let Ok(extra) = rx.try_recv() {
        extra.conn.close(
            quinn::VarInt::from_u32(3),
            b"primary handoff already in progress",
        );
    }
    picked
}

/// Run the session reconnect loop until the client cleanly disconnects or
/// the initial-connect / reconnect window expires.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn run_session(
    endpoint: quinn::Endpoint,
    session_id: [u8; 16],
    passkey: String,
    term: String,
    reconnect_timeout_secs: u64,
    connect_timeout_secs: u64,
    signal_timeout: Duration,
    extra_env: Vec<String>,
    remote_command: Option<String>,
    x11_enabled: bool,
) -> io::Result<()> {
    let port = endpoint.local_addr()?.port();
    vlog!(
        1,
        "[etrs] session {} port={}",
        hex_encode(&session_id),
        port
    );

    let active_conns = Arc::new(ActiveConns::new());
    let x11_real_cookie: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let mut _cleanup = None;
    let mut display_num = None;

    if x11_enabled {
        if let Some((d, unix_listener, tcp_listeners)) = bind_free_x11_display() {
            let cleanup = X11Cleanup {
                display_num: d,
                has_unix_socket: unix_listener.is_some(),
            };
            let fake_cookie: [u8; 16] = rand::random();
            let fake_cookie_hex = hex_encode(&fake_cookie);

            let status = std::process::Command::new("xauth")
                .arg("add")
                .arg(format!("localhost/unix:{d}"))
                .arg("MIT-MAGIC-COOKIE-1")
                .arg(&fake_cookie_hex)
                .status();

            let mut xauth_ok = false;
            match status {
                Ok(st) if st.success() => {
                    let status2 = std::process::Command::new("xauth")
                        .arg("add")
                        .arg(format!("localhost:{d}"))
                        .arg("MIT-MAGIC-COOKIE-1")
                        .arg(&fake_cookie_hex)
                        .status();
                    if let Ok(st2) = status2
                        && st2.success()
                    {
                        xauth_ok = true;
                    }
                }
                Ok(st) => {
                    vlog!(
                        1,
                        "[etrs] X11: warning: xauth add returned non-zero status: {st}"
                    );
                }
                Err(e) => {
                    vlog!(1, "[etrs] X11: warning: xauth command failed to run: {e}");
                }
            }

            if !xauth_ok {
                vlog!(
                    1,
                    "[etrs] X11: xauth failed; disabling X11 forwarding to prevent unauthenticated display exposure"
                );
                drop(unix_listener);
                drop(tcp_listeners);
                drop(cleanup);
            } else {
                display_num = Some(d);
                _cleanup = Some(cleanup);
                let active_conns_clone = Arc::clone(&active_conns);
                let fake_cookie_vec = fake_cookie.to_vec();
                let real_cookie_clone = Arc::clone(&x11_real_cookie);

                if let Some(unix_listener) = unix_listener {
                    let active_conns = Arc::clone(&active_conns_clone);
                    let fake_cookie = fake_cookie_vec.clone();
                    let real_cookie = Arc::clone(&real_cookie_clone);
                    tokio::spawn(async move {
                        while let Ok((stream, _)) = unix_listener.accept().await {
                            let active_conns = Arc::clone(&active_conns);
                            let fake_cookie = fake_cookie.clone();
                            let real_cookie = Arc::clone(&real_cookie);
                            tokio::spawn(async move {
                                let conn = active_conns.primary().await;
                                let rc = {
                                    let g = real_cookie.lock().await;
                                    g.clone()
                                };
                                if let (Some(c), Some(rc_val)) = (conn, rc)
                                    && let Ok((stream, setup_block)) =
                                        process_x11_setup(stream, &fake_cookie, &rc_val).await
                                {
                                    forward_x11_connection(stream, setup_block, c).await;
                                }
                            });
                        }
                    });
                }

                for listener in tcp_listeners {
                    let active_conns = Arc::clone(&active_conns_clone);
                    let fake_cookie = fake_cookie_vec.clone();
                    let real_cookie = Arc::clone(&real_cookie_clone);
                    tokio::spawn(async move {
                        while let Ok((stream, _)) = listener.accept().await {
                            let _ = stream.set_nodelay(true);
                            let active_conns = Arc::clone(&active_conns);
                            let fake_cookie = fake_cookie.clone();
                            let real_cookie = Arc::clone(&real_cookie);
                            tokio::spawn(async move {
                                let conn = active_conns.primary().await;
                                let rc = {
                                    let g = real_cookie.lock().await;
                                    g.clone()
                                };
                                if let (Some(c), Some(rc_val)) = (conn, rc)
                                    && let Ok((stream, setup_block)) =
                                        process_x11_setup(stream, &fake_cookie, &rc_val).await
                                {
                                    forward_x11_connection(stream, setup_block, c).await;
                                }
                            });
                        }
                    });
                }
            }
        } else {
            vlog!(1, "[etrs] X11: no free display numbers available");
        }
    }

    // ── PTY setup ────────────────────────────────────────────────────────────
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(io::Error::other)?;

    // With a remote command, run it via the user's shell (from $SHELL, same as
    // SSH does) so the PATH and environment match what the user expects.
    // Falls back to /bin/sh if $SHELL is unset.  Without a command, start the
    // user's default login shell (argv[0]="-zsh" sentinel via new_default_prog()).
    let mut cmd = if let Some(ref rcmd) = remote_command {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let mut c = CommandBuilder::new(&shell);
        c.arg("-c");
        c.arg(rcmd);
        c
    } else {
        CommandBuilder::new_default_prog()
    };
    if let Some(d) = display_num {
        cmd.env("DISPLAY", format!("localhost:{d}.0"));
    }
    cmd.env("TERM", &term);
    // Signal to shell startup scripts that this is an etr session, analogous
    // to SSH_CONNECTION / SSH_TTY set by OpenSSH.
    cmd.env("ETR_CONNECTION", "1");
    cmd.env("ETR_VERSION", env!("CARGO_PKG_VERSION"));
    // Pass SSH_CONNECTION through so shell startup scripts can detect loopback
    // connections (e.g. "etr localhost") via the client IP in its first field.
    if let Ok(v) = std::env::var("SSH_CONNECTION") {
        cmd.env("SSH_CONNECTION", v);
    }
    // Apply any extra env vars requested by the client (--env / config [client] env).
    for kv in &extra_env {
        if !is_safe_client_env_var(kv) {
            vlog!(1, "[etrs] ignoring unsafe or malformed bootstrap env var");
            continue;
        }
        if let Some((k, v)) = kv.split_once('=') {
            cmd.env(k, v);
        }
    }
    let mut child = pair.slave.spawn_command(cmd).map_err(io::Error::other)?;
    // Drop the parent's slave PTY handle immediately after spawn so the kernel
    // delivers EOF/EIO to `pty_reader` as soon as the child (and any descendant
    // holding the slave fd) closes it, after draining buffered PTY output.
    drop(pair.slave);

    let master_fd = pair.master.as_raw_fd();
    let mut pty_reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
    let mut pty_writer = pair.master.take_writer().map_err(io::Error::other)?;
    let master = Arc::new(Mutex::new(pair.master));

    // Channel: receive stdin keystrokes from client → write to PTY.
    let (pty_in_tx, mut pty_in_rx) = mpsc::channel::<Vec<u8>>(1000);
    tokio::task::spawn_blocking(move || {
        while let Some(data) = pty_in_rx.blocking_recv() {
            if pty_writer.write_all(&data).is_err() {
                break;
            }
            let _ = pty_writer.flush();
        }
    });

    let session_state = Arc::new(Mutex::new(SessionState::new(session_id, passkey.clone())));

    // outbound_pty_tx: current connection's PTY data channel (None = disconnected).
    let outbound_pty_tx: PtyTx = Arc::new(std::sync::Mutex::new(None));

    // Closed once `pty_reader` finishes draining the kernel PTY buffer (EOF/EIO).
    let pty_eof = Arc::new((std::sync::Mutex::new(false), Condvar::new()));

    // PTY reader: forwards PTY output into the session and the active connection.
    {
        let outbound_pty_tx = Arc::clone(&outbound_pty_tx);
        let session_state = Arc::clone(&session_state);
        let pty_eof_reader = Arc::clone(&pty_eof);
        tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 4096];
            loop {
                match pty_reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let data = buf[..n].to_vec();
                        let (seq, tx_opt) = {
                            let mut s = session_state.blocking_lock();
                            let st = s.stream_mut(0).expect("stream 0 always exists");
                            let seq = st.next_out_seq;
                            st.next_out_seq += 1;
                            st.record_send(seq, data.clone());
                            // Acquire `outbound_pty_tx` while holding `session_state`
                            // (matching `handle_connection` lock order) so no chunk
                            // can slip between `collect_replays` and channel handoff.
                            let tx_opt = outbound_pty_tx.lock().unwrap().clone();
                            (seq, tx_opt)
                        };
                        if let Some(tx) = tx_opt {
                            let _ = tx.blocking_send((seq, data));
                        }
                    }
                }
            }
            let (lock, cvar) = &*pty_eof_reader;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        });
    }

    // Shell-exit signal: set to true after child exit and PTY drain.
    let (shell_exit_tx, shell_exit_rx) = tokio::sync::watch::channel(false);

    // Captured before `child` moves into the watcher task below, because teardown
    // needs to be able to hang the shell up and the watcher owns the handle from
    // here on.  See `hangup_child` at the end of the reconnect loop for why simply
    // dropping the PTY is not enough.
    let child_pid = child.process_id();

    // Shell-exit watcher: waits for PTY drain then signals `shell_exit_tx`.
    {
        let pty_eof_watcher = Arc::clone(&pty_eof);
        let session_id_copy = session_id;
        let logout_fd = master_fd;
        tokio::task::spawn_blocking(move || {
            let _ = child.wait();
            vlog!(
                1,
                "[etrs] shell exited for {}",
                hex_encode(&session_id_copy)
            );
            // Wait for pty_reader to drain buffered kernel PTY bytes into
            // session_state and outbound_pty_tx before signalling shell exit.
            // Bounded at 250 ms so a background grandchild retaining the slave fd
            // cannot stall shutdown indefinitely.
            {
                let (lock, cvar) = &*pty_eof_watcher;
                let guard = lock.lock().unwrap();
                let _ = cvar.wait_timeout_while(guard, Duration::from_millis(250), |eof| !*eof);
            }
            let _ = shell_exit_tx.send(true);
            if let Some(fd) = logout_fd {
                login::record_logout(fd);
            }
        });
    }

    let active_reverse_listeners = Arc::new(Mutex::new(std::collections::HashSet::new()));

    // ── Reconnect loop ───────────────────────────────────────────────────────
    let reconnect_timeout = timeout_from_secs(reconnect_timeout_secs);
    let connect_timeout = timeout_from_secs(connect_timeout_secs);
    let mut has_ever_connected = false;
    let mut wait_started_at = tokio::time::Instant::now();

    use tokio::signal::unix::SignalKind;

    let mut sigterm =
        tokio::signal::unix::signal(SignalKind::terminate()).map_err(io::Error::other)?;
    let mut sighup = tokio::signal::unix::signal(SignalKind::hangup()).map_err(io::Error::other)?;
    // Single SIGUSR1 listener — intentionally NOT polled during active
    // connections (any signal delivered while connected is drained once the
    // connection ends).
    let mut sigusr1 =
        tokio::signal::unix::signal(SignalKind::user_defined1()).map_err(io::Error::other)?;
    // A second pair of listeners that cover the window while handle_connection
    // is running.  Tokio notifies every registered listener for a signal, so
    // a single SIGTERM wakes both; whichever select is currently being polled
    // will win.
    let mut sigterm_conn =
        tokio::signal::unix::signal(SignalKind::terminate()).map_err(io::Error::other)?;
    let mut sighup_conn =
        tokio::signal::unix::signal(SignalKind::hangup()).map_err(io::Error::other)?;

    // Publish `<pid>.toml` ONLY after all signal handlers (especially SIGUSR1)
    // are installed so `etrs --clean` / `pkill -USR1` never hits a startup
    // default-disposition window.
    let mode = if remote_command.is_some() {
        etr::sessions::SessionMode::Command
    } else {
        etr::sessions::SessionMode::Shell
    };
    let now = etr::sessions::now_unix_secs();
    let registry = Arc::new(Mutex::new(
        match etr::sessions::SessionRegistryGuard::register(
            etr::sessions::sessions_dir(),
            etr::sessions::SessionRecord {
                pid: std::process::id(),
                port,
                started_at: now,
                state: etr::sessions::SessionStatus::Waiting,
                peer: None,
                disconnected_at: Some(now),
                reconnect_timeout: reconnect_timeout_secs,
                connect_timeout: connect_timeout_secs,
                mode,
            },
        ) {
            Ok(g) => Some(g),
            Err(e) => {
                vlog!(1, "[etrs] warning: could not register session file: {e}");
                None
            }
        },
    ));

    let mut pending_primary: Option<PreemptedPrimary> = None;

    loop {
        let primary_input = if let Some(preempted) = pending_primary.take() {
            PrimaryInput::Preempted(Box::new(preempted))
        } else {
            let active_limit = if has_ever_connected {
                reconnect_timeout
            } else {
                connect_timeout
            };
            let remaining =
                active_limit.map(|limit| limit.saturating_sub(wait_started_at.elapsed()));
            if remaining == Some(Duration::ZERO) {
                if has_ever_connected {
                    vlog!(1, "[etrs] reconnect window expired, shutting down");
                } else {
                    vlog!(1, "[etrs] initial connect timeout expired, shutting down");
                }
                if has_ever_connected && let Some(fd) = master_fd {
                    tokio::task::spawn_blocking(move || login::record_logout(fd))
                        .await
                        .ok();
                }
                break;
            }

            let mut shell_rx = shell_exit_rx.clone();
            let incoming = tokio::select! {
                biased;
                _ = shell_rx.wait_for(|&v| v) => {
                    // Give a pending client up to 1 s to connect so it receives a
                    // clean Disconnect rather than timing out.
                    vlog!(1, "[etrs] shell exited; waiting briefly for any pending client...");
                    match tokio::time::timeout(
                        Duration::from_secs(1),
                        endpoint.accept(),
                    ).await {
                        Ok(Some(inc)) => inc,
                        _ => {
                            vlog!(1, "[etrs] no pending client, shutting down");
                            break;
                        }
                    }
                }
                _ = sigterm.recv() => {
                    vlog!(1, "[etrs] SIGTERM received, shutting down");
                    if has_ever_connected && let Some(fd) = master_fd {
                        tokio::task::spawn_blocking(move || login::record_logout(fd)).await.ok();
                    }
                    break;
                }
                _ = sighup.recv() => {
                    vlog!(1, "[etrs] SIGHUP received, shutting down");
                    if has_ever_connected && let Some(fd) = master_fd {
                        tokio::task::spawn_blocking(move || login::record_logout(fd)).await.ok();
                    }
                    break;
                }
                _ = sigusr1.recv() => {
                    let elapsed = wait_started_at.elapsed();
                    if elapsed >= signal_timeout {
                        vlog!(1, "[etrs] SIGUSR1 received while disconnected, shutting down");
                        if has_ever_connected && let Some(fd) = master_fd {
                            tokio::task::spawn_blocking(move || login::record_logout(fd))
                                .await
                                .ok();
                        }
                        break;
                    }
                    vlog!(
                        1,
                        "[etrs] SIGUSR1 ignored (disconnected {}s < signal_timeout {}s)",
                        elapsed.as_secs(),
                        signal_timeout.as_secs()
                    );
                    continue;
                }
                res = accept_with_optional_timeout(&endpoint, remaining) => {
                    match res {
                        Ok(Some(inc)) => inc,
                        // These two arms used to `break` without recording a logout, unlike
                        // every other exit from this loop (SIGTERM and SIGHUP above, the
                        // shell-exit watcher, and the signal path inside the session). The
                        // result was a utmp entry left behind on the single most likely way
                        // for a session to end -- the user walking away. Measured: an expired
                        // interactive session exits cleanly and still leaves
                        // `ktobias pts/3 ::1 via etr … gone - no logout` in utmp.
                        Ok(None) => {
                            vlog!(1, "[etrs] endpoint closed");
                            if has_ever_connected && let Some(fd) = master_fd {
                                tokio::task::spawn_blocking(move || login::record_logout(fd))
                                    .await
                                    .ok();
                            }
                            break;
                        }
                        Err(_) => {
                            if has_ever_connected {
                                vlog!(1, "[etrs] reconnect window expired, shutting down");
                            } else {
                                vlog!(1, "[etrs] initial connect timeout expired, shutting down");
                            }
                            if has_ever_connected && let Some(fd) = master_fd {
                                tokio::task::spawn_blocking(move || login::record_logout(fd))
                                    .await
                                    .ok();
                            }
                            break;
                        }
                    }
                }
            };

            let conn = match incoming.accept() {
                Ok(c) => c,
                Err(e) => {
                    vlog!(1, "[etrs] accept error: {e}");
                    continue;
                }
            };
            const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
            let conn = match tokio::time::timeout(HANDSHAKE_TIMEOUT, conn).await {
                Ok(Ok(c)) => c,
                Ok(Err(e)) => {
                    vlog!(1, "[etrs] QUIC handshake error: {e}");
                    continue;
                }
                Err(_) => {
                    vlog!(1, "[etrs] QUIC handshake timed out");
                    continue;
                }
            };
            PrimaryInput::Fresh(conn)
        };

        // Run handle_connection, but also watch for signals so that
        // `pkill etrs` during an active session is handled promptly.
        let (preempt_tx, mut preempt_rx) = mpsc::channel::<PreemptedPrimary>(1);
        let conn_for_sig = primary_input.conn().clone();
        let (outcome, signal_shutdown) = tokio::select! {
            r = handle_connection(
                endpoint.clone(),
                primary_input,
                session_id,
                &passkey,
                Arc::clone(&session_state),
                Arc::clone(&outbound_pty_tx),
                pty_in_tx.clone(),
                Arc::clone(&master),
                master_fd,
                Arc::clone(&active_conns),
                Arc::clone(&active_reverse_listeners),
                shell_exit_rx.clone(),
                Arc::clone(&x11_real_cookie),
                Arc::clone(&registry),
                preempt_tx,
                &mut preempt_rx,
            ) => (r, false),
            _ = sigterm_conn.recv() => {
                vlog!(1, "[etrs] SIGTERM during active session, closing connection");
                (
                    ConnectionOutcome {
                        authenticated: false,
                        clean_disconnect: false,
                        preempted: None,
                    },
                    true,
                )
            }
            _ = sighup_conn.recv() => {
                vlog!(1, "[etrs] SIGHUP during active session, closing connection");
                (
                    ConnectionOutcome {
                        authenticated: false,
                        clean_disconnect: false,
                        preempted: None,
                    },
                    true,
                )
            }
        };

        *outbound_pty_tx.lock().unwrap() = None;
        active_conns.clear_primary().await;
        let preempted = if signal_shutdown {
            conn_for_sig.close(quinn::VarInt::from_u32(0), b"server shutdown");
            close_preempt_queue(outcome.preempted, &mut preempt_rx, b"server shutdown");
            None
        } else if outcome.clean_disconnect {
            close_preempt_queue(outcome.preempted, &mut preempt_rx, b"session ended");
            None
        } else {
            take_preempt_handoff(outcome.preempted, &mut preempt_rx)
        };
        let bulk_reason: &[u8] = if signal_shutdown {
            b"server shutdown"
        } else {
            b"primary session ended"
        };
        active_conns.close_and_clear_bulk_tcp(bulk_reason).await;
        if signal_shutdown {
            // Allow Quinn to flush CONNECTION_CLOSE frames.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        if outcome.authenticated {
            has_ever_connected = true;
            wait_started_at = tokio::time::Instant::now();
            drain_signal(&mut sigusr1).await;
            if !outcome.clean_disconnect
                && !signal_shutdown
                && preempted.is_none()
                && let Some(ref mut g) = *registry.lock().await
            {
                g.set_disconnected();
            }
        }

        if outcome.clean_disconnect {
            vlog!(1, "[etrs] session ended cleanly, shutting down");
            break;
        }
        if signal_shutdown {
            vlog!(1, "[etrs] shutting down after signal");
            if let Some(fd) = master_fd {
                tokio::task::spawn_blocking(move || login::record_logout(fd))
                    .await
                    .ok();
            }
            break;
        }
        pending_primary = preempted;
    }

    drop(registry);

    // Every path out of the loop above lands here. If the shell or a child
    // retaining the slave PTY fd is still running, hang it up before returning
    // -- otherwise dropping the runtime would block on `pty_reader`.
    let pty_closed = *pty_eof.0.lock().unwrap();
    if !*shell_exit_rx.borrow() || !pty_closed {
        hangup_child(child_pid).await;
    }

    Ok(())
}

/// Hang up the session's shell so `run_session` can actually return.
///
/// **This is not tidiness, it is the difference between exiting and not.** Dropping
/// the runtime waits for `spawn_blocking` tasks, and two of them — the PTY reader
/// blocked in `read()` on the master, and the watcher blocked in `child.wait()` —
/// only finish when the shell exits. Worse, they *cause* the condition they wait on:
/// the reader holds a clone of the PTY master, so the master is never fully dropped,
/// so the kernel never sends a hangup, so the shell never exits. A self-sustaining
/// deadlock, and the reason the PTY closing cannot be relied on to break it.
///
/// Measured before this existed: `etr host 'sleep 600'`, SIGTERM at t=2s into a 12s
/// shell, process exited 9.7s later — exactly when the shell ended, not when it was
/// asked to stop. With a long-running command it never exited at all. Interactive
/// sessions were unaffected, because a login shell exits on its own and breaks the
/// cycle; that asymmetry is what made this look like "SIGTERM is ignored".
///
/// `SIGHUP` to the **process group**, which is what a real terminal hangup delivers,
/// so the shell and anything it started in the foreground all get it. portable_pty
/// puts the child in its own session, so its pgid equals its pid.
///
/// SIGHUP alone is not sufficient and this was verified rather than assumed: a command
/// that installs `SIG_IGN` for SIGHUP kept the process alive past 25 s. Since the whole
/// point is that this function must always succeed, it escalates to `SIGKILL`, which
/// cannot be ignored.
#[cfg(unix)]
async fn hangup_child(child_pid: Option<u32>) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    let Some(pid) = child_pid else {
        return;
    };
    let pgid = Pid::from_raw(pid as i32);
    vlog!(
        1,
        "[etrs] hanging up shell (pgid {pid}) so teardown can complete"
    );
    // ESRCH just means it already exited between the check and here -- not an error.
    let _ = killpg(pgid, Signal::SIGHUP);

    // Well-behaved shells and commands are gone well inside this window; the loop
    // exits as soon as the group does, so the common case costs one 50 ms tick.
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if killpg(pgid, None).is_err() {
            return; // group gone
        }
    }

    // Still there after a second: it is ignoring SIGHUP.
    //
    // The theoretical hazard is pid reuse -- once the watcher reaps the child, this
    // pgid could in principle name something else. The window is the second above, the
    // probe immediately before means the group still existed at the end of it, and
    // Linux allocates pids sequentially across a 4M space, so reuse inside a second
    // would need millions of intervening spawns. This is the same SIGHUP-then-SIGKILL
    // escalation sshd, tmux and systemd all perform, and the alternative -- a process
    // that never exits -- is the defect being fixed.
    vlog!(
        1,
        "[etrs] shell ignored SIGHUP; sending SIGKILL to pgid {pid}"
    );
    let _ = killpg(pgid, Signal::SIGKILL);
}

type PtyTx = Arc<std::sync::Mutex<Option<mpsc::Sender<(u64, Vec<u8>)>>>>;

#[cfg(unix)]
enum CtrlOutbound {
    Msg(Envelope),
    Disconnect(tokio::sync::oneshot::Sender<()>),
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Active QUIC connections for the live session: the primary control/PTY/UDP
/// connection plus an optional auxiliary connection carrying bulk TCP forwards.
struct ActiveConns {
    primary: Mutex<Option<quinn::Connection>>,
    bulk_tcp: Mutex<Option<quinn::Connection>>,
}

impl ActiveConns {
    fn new() -> Self {
        Self {
            primary: Mutex::new(None),
            bulk_tcp: Mutex::new(None),
        }
    }

    async fn set_primary(&self, conn: quinn::Connection) {
        *self.primary.lock().await = Some(conn);
    }

    async fn clear_primary(&self) {
        *self.primary.lock().await = None;
    }

    async fn primary(&self) -> Option<quinn::Connection> {
        self.primary.lock().await.clone()
    }

    async fn set_bulk_tcp(&self, conn: quinn::Connection) {
        let mut g = self.bulk_tcp.lock().await;
        if let Some(old) = g.take()
            && old.stable_id() != conn.stable_id()
        {
            old.close(
                quinn::VarInt::from_u32(0),
                b"superseded by new bulk connection",
            );
        }
        *g = Some(conn);
    }

    async fn clear_bulk_tcp_if_id(&self, id: usize) {
        let mut g = self.bulk_tcp.lock().await;
        if g.as_ref().is_some_and(|c| c.stable_id() == id) {
            *g = None;
        }
    }

    async fn close_and_clear_bulk_tcp(&self, reason: &[u8]) {
        let old = self.bulk_tcp.lock().await.take();
        if let Some(c) = old {
            c.close(quinn::VarInt::from_u32(0), reason);
        }
    }

    /// Prefer the dedicated bulk-TCP QUIC connection when connected; fall back
    /// to the primary connection for older clients or transient reconnect gaps.
    async fn tcp_forward(&self) -> Option<quinn::Connection> {
        if let Some(c) = self.bulk_tcp.lock().await.clone()
            && c.close_reason().is_none()
        {
            return Some(c);
        }
        self.primary().await
    }
}

/// Handle one QUIC connection.  Reports whether authentication succeeded and
/// whether the client ended with a clean `Disconnect`.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    endpoint: quinn::Endpoint,
    primary_input: PrimaryInput,
    session_id: [u8; 16],
    passkey: &str,
    session_state: Arc<Mutex<SessionState>>,
    outbound_pty_tx: PtyTx,
    pty_in_tx: mpsc::Sender<Vec<u8>>,
    master: Arc<Mutex<Box<dyn portable_pty::MasterPty + Send>>>,
    master_fd: Option<std::os::unix::io::RawFd>,
    active_conns: Arc<ActiveConns>,
    active_reverse_listeners: Arc<Mutex<std::collections::HashSet<String>>>,
    mut shell_exit_rx: tokio::sync::watch::Receiver<bool>,
    x11_real_cookie: Arc<Mutex<Option<Vec<u8>>>>,
    registry: Arc<Mutex<Option<etr::sessions::SessionRegistryGuard>>>,
    preempt_tx: mpsc::Sender<PreemptedPrimary>,
    preempt_rx: &mut mpsc::Receiver<PreemptedPrimary>,
) -> ConnectionOutcome {
    let (conn, mut ctrl_send, mut ctrl_recv, session_open) = match primary_input {
        PrimaryInput::Preempted(p) => {
            vlog!(
                1,
                "[etrs] resuming superseded primary from {} session={}",
                p.conn.remote_address(),
                hex_encode(&session_id)
            );
            (p.conn, p.ctrl_send, p.ctrl_recv, p.session_open)
        }
        PrimaryInput::Fresh(conn) => {
            let peer = conn.remote_address();
            vlog!(
                1,
                "[etrs] connection from {} session={}",
                peer,
                hex_encode(&session_id)
            );

            // ── Control stream: first stream the client opens (bounded by timeout) ──
            const SESSION_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
            let handshake_res = tokio::time::timeout(SESSION_OPEN_TIMEOUT, async {
                let (ctrl_send, mut ctrl_recv) = conn
                    .accept_bi()
                    .await
                    .map_err(|e| format!("accept_bi error: {e}"))?;
                let tag = quic::read_tag(&mut ctrl_recv)
                    .await
                    .map_err(|e| format!("read tag error: {e}"))?;
                if tag != TAG_CONTROL {
                    return Err(format!("expected control tag, got 0x{tag:02x}"));
                }
                let session_open = match quic::read_msg(&mut ctrl_recv).await {
                    Ok(Some(env)) => match env.payload {
                        Some(Payload::SessionOpen(so)) => so,
                        _ => return Err("expected SessionOpen".to_string()),
                    },
                    _ => return Err("failed to read SessionOpen".to_string()),
                };
                Ok((ctrl_send, ctrl_recv, session_open))
            })
            .await;

            let (ctrl_send, ctrl_recv, session_open) = match handshake_res {
                Ok(Ok(tuple)) => tuple,
                Ok(Err(msg)) => {
                    vlog!(1, "[etrs] {msg}");
                    conn.close(quinn::VarInt::from_u32(1), b"invalid control handshake");
                    return ConnectionOutcome {
                        authenticated: false,
                        clean_disconnect: false,
                        preempted: None,
                    };
                }
                Err(_) => {
                    vlog!(1, "[etrs] SessionOpen timed out from {peer}");
                    conn.close(quinn::VarInt::from_u32(1), b"handshake timeout");
                    return ConnectionOutcome {
                        authenticated: false,
                        clean_disconnect: false,
                        preempted: None,
                    };
                }
            };

            // Verify session identity and passkey in constant time before recording login or
            // mutating any session state.
            if !quic::constant_time_eq(&session_open.session_id, &session_id) {
                vlog!(1, "[etrs] session_id mismatch from {peer}");
                conn.close(quinn::VarInt::from_u32(1), b"authentication failed");
                return ConnectionOutcome {
                    authenticated: false,
                    clean_disconnect: false,
                    preempted: None,
                };
            }
            if !quic::constant_time_eq(session_open.passkey.as_bytes(), passkey.as_bytes()) {
                vlog!(1, "[etrs] passkey mismatch from {peer}");
                conn.close(quinn::VarInt::from_u32(1), b"authentication failed");
                return ConnectionOutcome {
                    authenticated: false,
                    clean_disconnect: false,
                    preempted: None,
                };
            }

            // Refuse auxiliary bulk-TCP connections when no primary session is active,
            // before mutating registry, utmp, or session state.
            if session_open.bulk_tcp {
                vlog!(
                    1,
                    "[etrs] rejecting stray bulk TCP connection from {peer} (no active primary session)"
                );
                conn.close(quinn::VarInt::from_u32(2), b"no active primary session");
                return ConnectionOutcome {
                    authenticated: false,
                    clean_disconnect: false,
                    preempted: None,
                };
            }

            (conn, ctrl_send, ctrl_recv, session_open)
        }
    };
    let peer = conn.remote_address();

    if let Some(ref mut g) = *registry.lock().await {
        g.set_connected(peer.ip().to_canonical().to_string());
    }

    if let Some(fd) = master_fd {
        let addr = format!(
            "{} via etr [{}]",
            peer.ip().to_canonical(),
            std::process::id()
        );
        tokio::task::spawn_blocking(move || login::record_login(fd, &addr))
            .await
            .ok();
    }

    vlog!(2, "[etrs] session verified peer={peer}");
    vlog!(3, "[etrs] {}", etr::quic::format_local_offered_tls_info());
    if let Some(peer_offered) = etr::quic::format_peer_offered_tls_info(&conn) {
        vlog!(3, "[etrs] {peer_offered}");
    }
    vlog!(2, "[etrs] {}", etr::quic::format_connection_tls_info(&conn));

    if session_open.x11_enabled {
        let mut rc = x11_real_cookie.lock().await;
        *rc = Some(session_open.x11_auth_cookie.clone());
    }

    // Apply client acks and build SessionAccept (`stream0_replays` is snapshotted
    // atomically alongside `outbound_pty_tx` setup below so no live chunk slips
    // past the boundary).
    let server_last = {
        let mut s = session_state.lock().await;
        s.apply_server_acks(&session_open.last_received_seq);
        s.last_received_map()
    };

    let session_accept = Envelope {
        payload: Some(Payload::SessionAccept(SessionAccept {
            last_received_seq: server_last,
            supports_bulk_tcp: true,
        })),
    };
    if quic::write_msg(&mut ctrl_send, &session_accept)
        .await
        .is_err()
    {
        return ConnectionOutcome {
            authenticated: true,
            clean_disconnect: false,
            preempted: None,
        };
    }

    // Update active primary connection and spawn the auxiliary endpoint acceptor on
    // the same QUIC endpoint while this primary session is active (handles both
    // `bulk_tcp=true` TCP-forward channels and seamless primary reconnect preemption).
    active_conns.set_primary(conn.clone()).await;

    let bulk_passkey = passkey.to_string();
    let bulk_active_conns = Arc::clone(&active_conns);
    let bulk_session_state = Arc::clone(&session_state);
    let (bulk_shutdown_tx, bulk_shutdown_rx) = tokio::sync::watch::channel(false);
    let _bulk_accept_guard = AbortOnDrop(tokio::spawn(async move {
        let handshake_sem = Arc::new(tokio::sync::Semaphore::new(16));
        while let Some(incoming) = endpoint.accept().await {
            let Ok(permit) = Arc::clone(&handshake_sem).try_acquire_owned() else {
                vlog!(
                    1,
                    "[etrs] bulk TCP handshake limit reached; refusing connection"
                );
                incoming.refuse();
                continue;
            };
            let passkey = bulk_passkey.clone();
            let active_conns = Arc::clone(&bulk_active_conns);
            let session_state = Arc::clone(&bulk_session_state);
            let mut shutdown_rx = bulk_shutdown_rx.clone();
            let preempt_tx = preempt_tx.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.wait_for(|&v| v) => {}
                    _ = accept_bulk_tcp_incoming(
                        incoming,
                        permit,
                        session_id,
                        passkey,
                        active_conns,
                        session_state,
                        preempt_tx,
                    ) => {}
                }
            });
        }
    }));

    // Spawn reverse port forwarding listeners
    {
        let mut started = active_reverse_listeners.lock().await;
        let gateway = session_open.gateway_ports;
        for spec_str in &session_open.reverse_forwards {
            if !started.contains(spec_str) {
                if let Ok(spec) = etr::forward::ForwardSpec::parse(spec_str) {
                    let active_conns_clone = Arc::clone(&active_conns);
                    match spec.proto {
                        ForwardProto::Tcp => {
                            tokio::spawn(run_tcp_reverse_listener(
                                spec,
                                active_conns_clone,
                                gateway,
                            ));
                        }
                        ForwardProto::Udp => {
                            tokio::spawn(run_udp_reverse_listener(
                                spec,
                                active_conns_clone,
                                gateway,
                            ));
                        }
                    }
                    started.insert(spec_str.clone());
                } else {
                    vlog!(1, "[etrs] failed to parse reverse forward spec: {spec_str}");
                }
            }
        }
    }

    // ── Per-connection channels ───────────────────────────────────────────
    // Snapshot replay chunks under `session_state` while installing `pty_ob_tx`
    // so live output from `pty_reader` cannot be duplicated or skipped.
    let (pty_ob_tx, mut pty_ob_rx) = mpsc::channel::<(u64, Vec<u8>)>(1000);
    let stream0_replays: Vec<(u64, Vec<u8>)> = {
        let s = session_state.lock().await;
        let replays = s.collect_replays(&session_open.last_received_seq);
        *outbound_pty_tx.lock().unwrap() = Some(pty_ob_tx.clone());
        replays.get(&0).cloned().unwrap_or_default()
    };

    let (ctrl_ob_tx, mut ctrl_ob_rx) = mpsc::channel::<CtrlOutbound>(64);

    // ── Wait for the PTY stream (second stream the client opens) ──────────
    // Meanwhile, accept incoming streams and dispatch them in a separate task.
    let (pty_stream_tx, pty_stream_rx) =
        tokio::sync::oneshot::channel::<(quinn::SendStream, quinn::RecvStream)>();

    let conn_dispatch = conn.clone();
    let session_state_fwd = Arc::clone(&session_state);
    let mut dispatch_task = tokio::spawn(async move {
        let mut pty_tx = Some(pty_stream_tx);
        loop {
            let (fwd_send, mut fwd_recv) = match conn_dispatch.accept_bi().await {
                Ok(s) => s,
                Err(_) => break,
            };
            let tag = match quic::read_tag(&mut fwd_recv).await {
                Ok(t) => t,
                Err(_) => break,
            };
            match tag {
                TAG_PTY => {
                    if let Some(tx) = pty_tx.take() {
                        let _ = tx.send((fwd_send, fwd_recv));
                    }
                }
                TAG_FORWARD => {
                    let so = match quic::read_msg(&mut fwd_recv).await {
                        Ok(Some(env)) => match env.payload {
                            Some(Payload::StreamOpen(so)) => so,
                            _ => continue,
                        },
                        _ => break,
                    };
                    let proto =
                        ForwardProto::try_from(so.forward_proto).unwrap_or(ForwardProto::Tcp);
                    let ss = Arc::clone(&session_state_fwd);
                    match proto {
                        ForwardProto::Tcp => {
                            tokio::spawn(serve_tcp_forward(so, fwd_send, fwd_recv, ss));
                        }
                        ForwardProto::Udp => {
                            tokio::spawn(serve_udp_forward(so, fwd_send, fwd_recv, ss));
                        }
                    }
                }
                _ => {
                    vlog!(1, "[etrs] unknown stream tag 0x{tag:02x}, ignoring");
                }
            }
        }
    });

    let (mut pty_send, mut pty_recv) = tokio::select! {
        r = pty_stream_rx => match r {
            Ok(s) => s,
            Err(_) => {
                dispatch_task.abort();
                let _ = bulk_shutdown_tx.send(true);
                drop(_bulk_accept_guard);
                let preempted = take_preempt_handoff(None, preempt_rx);
                if preempted.is_some() {
                    conn.close(quinn::VarInt::from_u32(0), b"superseded by reconnect");
                }
                active_conns
                    .close_and_clear_bulk_tcp(b"primary session ended")
                    .await;
                return ConnectionOutcome {
                    authenticated: true,
                    clean_disconnect: false,
                    preempted,
                };
            }
        },
        Some(next_primary) = preempt_rx.recv() => {
            dispatch_task.abort();
            let _ = bulk_shutdown_tx.send(true);
            drop(_bulk_accept_guard);
            let preempted = take_preempt_handoff(Some(next_primary), preempt_rx);
            conn.close(quinn::VarInt::from_u32(0), b"superseded by reconnect");
            active_conns
                .close_and_clear_bulk_tcp(b"primary session ended")
                .await;
            return ConnectionOutcome {
                authenticated: true,
                clean_disconnect: false,
                preempted,
            };
        }
    };

    // ── PTY output writer: replays + ob_rx → QUIC PTY send stream ───────
    // Flush queued PTY output and finish Stream 2 BEFORE emitting `Disconnect`
    // on Stream 0 so fast-exit command output never races behind `Disconnect`.
    let pty_finished_sent = Arc::new(AtomicBool::new(false));
    let pty_flushed = Arc::new(AtomicBool::new(false));
    let pty_finished_w = Arc::clone(&pty_finished_sent);
    let pty_flushed_w = Arc::clone(&pty_flushed);
    let ctrl_ob_tx_pty = ctrl_ob_tx.clone();
    let outbound_pty_tx_writer = Arc::clone(&outbound_pty_tx);
    let pty_ob_tx_writer = pty_ob_tx.clone();
    let mut pty_writer_task = tokio::spawn(async move {
        for (seq, data) in stream0_replays {
            vlog!(3, "[etrs] pty replay→client seq={seq} bytes={}", data.len());
            if quic::write_pty_chunk(&mut pty_send, seq, &data)
                .await
                .is_err()
            {
                return false;
            }
        }
        loop {
            tokio::select! {
                biased;
                // Poll shell exit FIRST so an orphaned background process still
                // writing to the PTY after `pty_eof`'s 250 ms wait cannot starve
                // `Disconnect` indefinitely.
                exited = async { shell_exit_rx.wait_for(|&v| v).await.is_ok() } => {
                    if !exited {
                        return false;
                    }
                    {
                        let mut slot = outbound_pty_tx_writer.lock().unwrap();
                        if slot.as_ref().is_some_and(|cur| cur.same_channel(&pty_ob_tx_writer)) {
                            *slot = None;
                        }
                    }
                    const MAX_EXIT_DRAIN_CHUNKS: usize = 1000;
                    for _ in 0..MAX_EXIT_DRAIN_CHUNKS {
                        let Ok((seq, data)) = pty_ob_rx.try_recv() else {
                            break;
                        };
                        vlog!(3, "[etrs] pty→client seq={seq} bytes={}", data.len());
                        if quic::write_pty_chunk(&mut pty_send, seq, &data)
                            .await
                            .is_err()
                        {
                            return false;
                        }
                    }
                    let _ = pty_send.finish();
                    pty_finished_w.store(true, Ordering::Release);
                    let _ = tokio::time::timeout(Duration::from_secs(2), pty_send.stopped()).await;
                    pty_flushed_w.store(true, Ordering::Release);
                    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                    let _ = ctrl_ob_tx_pty.send(CtrlOutbound::Disconnect(ack_tx)).await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), ack_rx).await;
                    return true;
                }
                item = pty_ob_rx.recv() => {
                    match item {
                        Some((seq, data)) => {
                            vlog!(3, "[etrs] pty→client seq={seq} bytes={}", data.len());
                            if quic::write_pty_chunk(&mut pty_send, seq, &data)
                                .await
                                .is_err()
                            {
                                return false;
                            }
                        }
                        None => return false,
                    }
                }
            }
        }
    });

    // ── PTY input reader: QUIC PTY recv stream → pty_in_tx ───────────────
    let session_r = Arc::clone(&session_state);
    let pty_in_tx2 = pty_in_tx.clone();
    let mut pty_reader_task = tokio::spawn(async move {
        while let Ok(Some((seq, data))) = quic::read_pty_chunk(&mut pty_recv).await {
            vlog!(3, "[etrs] pty←client seq={seq} bytes={}", data.len());
            {
                let mut s = session_r.lock().await;
                if let Some(st) = s.stream_mut(0) {
                    st.next_in_seq = seq + 1;
                }
            }
            let _ = pty_in_tx2.send(data).await;
        }
    });

    // ── Control writer: ctrl_ob_rx → QUIC ctrl send stream ───────────────
    let mut ctrl_writer_task = tokio::spawn(async move {
        while let Some(item) = ctrl_ob_rx.recv().await {
            match item {
                CtrlOutbound::Msg(env) => {
                    if let Some(Payload::Heartbeat(ref hb)) = env.payload {
                        vlog!(3, "[etrs] hb→client acks={:?}", hb.last_received_seq);
                    }
                    if quic::write_msg(&mut ctrl_send, &env).await.is_err() {
                        break;
                    }
                }
                CtrlOutbound::Disconnect(ack_tx) => {
                    let disc = Envelope {
                        payload: Some(Payload::Disconnect(Disconnect {})),
                    };
                    let _ = quic::write_msg(&mut ctrl_send, &disc).await;
                    let _ = ctrl_send.finish();
                    let _ =
                        tokio::time::timeout(Duration::from_millis(500), ctrl_send.stopped()).await;
                    let _ = ack_tx.send(());
                    // Let `pty_writer_task` return `clean=true` to `select!` rather
                    // than racing it down as `false`.
                    std::future::pending::<()>().await;
                }
            }
        }
    });

    // ── Control reader: QUIC ctrl recv stream → dispatch ─────────────────
    let master_r = Arc::clone(&master);
    let session_ctrl = Arc::clone(&session_state);
    let mut ctrl_reader_task = tokio::spawn(async move {
        loop {
            match quic::read_msg(&mut ctrl_recv).await {
                Ok(Some(env)) => match env.payload {
                    Some(Payload::TerminalResize(tr)) => {
                        let m = master_r.lock().await;
                        let _ = m.resize(PtySize {
                            rows: tr.rows as u16,
                            cols: tr.cols as u16,
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                        vlog!(3, "[etrs] resize {}x{}", tr.cols, tr.rows);
                    }
                    Some(Payload::Disconnect(_)) => return true,
                    Some(Payload::Heartbeat(hb)) => {
                        session_ctrl
                            .lock()
                            .await
                            .apply_server_acks(&hb.last_received_seq);
                        vlog!(3, "[etrs] hb←client acks={:?}", hb.last_received_seq);
                    }
                    _ => {}
                },
                _ => return false,
            }
        }
    });

    // ── Heartbeat task ────────────────────────────────────────────────────
    let hb_ctrl_tx = ctrl_ob_tx.clone();
    let session_hb = Arc::clone(&session_state);
    let mut hb_task = tokio::spawn(async move {
        use etr::protocol::Heartbeat;
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let last_received_seq = session_hb.lock().await.last_received_map();
            if hb_ctrl_tx
                .send(CtrlOutbound::Msg(Envelope {
                    payload: Some(Payload::Heartbeat(Heartbeat { last_received_seq })),
                }))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // ── Wait for any task to finish ───────────────────────────────────────
    let (clean, preempted) = tokio::select! {
        r = &mut ctrl_reader_task => (r.unwrap_or(false), None),
        r = &mut pty_writer_task  => (r.unwrap_or(false), None),
        _ = &mut pty_reader_task  => (false, None),
        _ = &mut ctrl_writer_task => (false, None),
        _ = &mut hb_task          => (false, None),
        _ = &mut dispatch_task    => (false, None),
        Some(next_primary) = preempt_rx.recv() => (false, Some(next_primary)),
    };

    // An older/fast client closing the connection cleanly (`ApplicationClosed(0)`)
    // right after reading our Stream 2 FIN can race `ctrl_reader_task` ahead of
    // `pty_writer_task`'s return; treat that as clean teardown rather than
    // lingering for the reconnect window.
    let peer_closed_cleanly = matches!(
        conn.close_reason(),
        Some(quinn::ConnectionError::ApplicationClosed(ref c))
            if c.error_code == quinn::VarInt::from_u32(0)
    );
    let clean = clean
        || pty_flushed.load(Ordering::Acquire)
        || (pty_finished_sent.load(Ordering::Acquire) && peer_closed_cleanly);

    ctrl_reader_task.abort();
    pty_writer_task.abort();
    pty_reader_task.abort();
    ctrl_writer_task.abort();
    hb_task.abort();
    dispatch_task.abort();
    let _ = bulk_shutdown_tx.send(true);
    drop(_bulk_accept_guard);
    let preempted = if clean {
        close_preempt_queue(preempted, preempt_rx, b"session ended");
        None
    } else {
        take_preempt_handoff(preempted, preempt_rx)
    };
    if preempted.is_some() {
        conn.close(quinn::VarInt::from_u32(0), b"superseded by reconnect");
    }
    active_conns
        .close_and_clear_bulk_tcp(b"primary session ended")
        .await;

    // Report the QUIC-level reason, not just clean/unclean.
    //
    // `clean=false` on its own is unactionable, and that is not hypothetical: a forwarding
    // stream that saturated the link tore the whole connection down with a specific transport
    // error, and every log on both sides said only "connection lost" / "clean=false". The
    // reason existed in quinn the entire time and nothing printed it.
    vlog!(
        1,
        "[etrs] connection from {} ended (clean={}, reason={:?})",
        peer,
        clean,
        conn.close_reason()
    );
    ConnectionOutcome {
        authenticated: true,
        clean_disconnect: clean,
        preempted,
    }
}

/// Authenticate incoming QUIC connections on the active session's endpoint:
/// accepts auxiliary `bulk_tcp` forward channels directly and hands off
/// authenticated non-bulk primary reconnects to supersede the active primary.
#[cfg(unix)]
async fn accept_bulk_tcp_incoming(
    incoming: quinn::Incoming,
    permit: tokio::sync::OwnedSemaphorePermit,
    session_id: [u8; 16],
    passkey: String,
    active_conns: Arc<ActiveConns>,
    session_state: Arc<Mutex<SessionState>>,
    preempt_tx: mpsc::Sender<PreemptedPrimary>,
) {
    let conn = match incoming.accept() {
        Ok(c) => c,
        Err(e) => {
            vlog!(1, "[etrs] bulk TCP accept error: {e}");
            return;
        }
    };
    const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
    let conn = match tokio::time::timeout(HANDSHAKE_TIMEOUT, conn).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            vlog!(1, "[etrs] bulk TCP QUIC handshake error: {e}");
            return;
        }
        Err(_) => {
            vlog!(1, "[etrs] bulk TCP QUIC handshake timed out");
            return;
        }
    };
    let peer = conn.remote_address();

    const SESSION_OPEN_TIMEOUT: Duration = Duration::from_secs(10);
    let handshake_res = tokio::time::timeout(SESSION_OPEN_TIMEOUT, async {
        let (ctrl_send, mut ctrl_recv) = conn
            .accept_bi()
            .await
            .map_err(|e| format!("accept_bi error: {e}"))?;
        let tag = quic::read_tag(&mut ctrl_recv)
            .await
            .map_err(|e| format!("read tag error: {e}"))?;
        if tag != TAG_CONTROL {
            return Err(format!("expected control tag, got 0x{tag:02x}"));
        }
        let session_open = match quic::read_msg(&mut ctrl_recv).await {
            Ok(Some(env)) => match env.payload {
                Some(Payload::SessionOpen(so)) => so,
                _ => return Err("expected SessionOpen".to_string()),
            },
            _ => return Err("failed to read SessionOpen".to_string()),
        };
        Ok((ctrl_send, ctrl_recv, session_open))
    })
    .await;

    let (mut ctrl_send, ctrl_recv, session_open) = match handshake_res {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(msg)) => {
            vlog!(1, "[etrs] bulk TCP handshake error from {peer}: {msg}");
            conn.close(quinn::VarInt::from_u32(1), b"invalid control handshake");
            return;
        }
        Err(_) => {
            vlog!(1, "[etrs] bulk TCP SessionOpen timed out from {peer}");
            conn.close(quinn::VarInt::from_u32(1), b"handshake timeout");
            return;
        }
    };

    if !quic::constant_time_eq(&session_open.session_id, &session_id)
        || !quic::constant_time_eq(session_open.passkey.as_bytes(), passkey.as_bytes())
    {
        vlog!(1, "[etrs] bulk TCP authentication failed from {peer}");
        conn.close(quinn::VarInt::from_u32(1), b"authentication failed");
        return;
    }

    drop(permit);

    if !session_open.bulk_tcp {
        let handoff = PreemptedPrimary {
            conn,
            ctrl_send,
            ctrl_recv,
            session_open,
        };
        match preempt_tx.try_send(handoff) {
            Ok(()) => {
                vlog!(
                    1,
                    "[etrs] authenticated primary reconnect from {peer}; superseding active primary"
                );
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(h)) => {
                vlog!(
                    1,
                    "[etrs] rejecting primary reconnect from {peer}; handoff already in progress"
                );
                h.conn.close(
                    quinn::VarInt::from_u32(3),
                    b"primary handoff already in progress",
                );
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(h)) => {
                vlog!(
                    1,
                    "[etrs] rejecting primary reconnect from {peer}; active primary closing"
                );
                h.conn
                    .close(quinn::VarInt::from_u32(3), b"primary session closing");
            }
        }
        return;
    }

    let accept = Envelope {
        payload: Some(Payload::SessionAccept(SessionAccept {
            last_received_seq: Default::default(),
            supports_bulk_tcp: true,
        })),
    };
    if quic::write_msg(&mut ctrl_send, &accept).await.is_err() {
        return;
    }

    vlog!(
        1,
        "[etrs] bulk TCP connection from {} session={}",
        peer,
        hex_encode(&session_id)
    );
    vlog!(
        3,
        "[etrs] bulk TCP {}",
        etr::quic::format_local_offered_tls_info()
    );
    if let Some(peer_offered) = etr::quic::format_peer_offered_tls_info(&conn) {
        vlog!(3, "[etrs] bulk TCP {peer_offered}");
    }
    vlog!(
        2,
        "[etrs] bulk TCP {}",
        etr::quic::format_connection_tls_info(&conn)
    );
    active_conns.set_bulk_tcp(conn.clone()).await;
    serve_bulk_tcp_connection(conn, ctrl_send, ctrl_recv, session_state, active_conns).await;
}

/// Serve `TAG_FORWARD` TCP streams on an authenticated bulk-TCP QUIC connection.
#[cfg(unix)]
async fn serve_bulk_tcp_connection(
    conn: quinn::Connection,
    _ctrl_send: quinn::SendStream,
    _ctrl_recv: quinn::RecvStream,
    session_state: Arc<Mutex<SessionState>>,
    active_conns: Arc<ActiveConns>,
) {
    let peer = conn.remote_address();
    let conn_id = conn.stable_id();
    while let Ok((mut fwd_send, mut fwd_recv)) = conn.accept_bi().await {
        let ss = Arc::clone(&session_state);
        tokio::spawn(async move {
            let Ok(tag) = quic::read_tag(&mut fwd_recv).await else {
                return;
            };
            if tag != TAG_FORWARD {
                vlog!(1, "[etrs] bulk TCP: rejecting non-forward tag 0x{tag:02x}");
                let _ = fwd_send.finish();
                return;
            }
            let so = match quic::read_msg(&mut fwd_recv).await {
                Ok(Some(env)) => match env.payload {
                    Some(Payload::StreamOpen(so)) => so,
                    _ => {
                        let _ = fwd_send.finish();
                        return;
                    }
                },
                _ => return,
            };
            if so.stream_type != etr::protocol::StreamType::PortForward as i32
                || ForwardProto::try_from(so.forward_proto) != Ok(ForwardProto::Tcp)
            {
                vlog!(
                    1,
                    "[etrs] bulk TCP: rejecting non-TCP stream (type={}, proto={})",
                    so.stream_type,
                    so.forward_proto
                );
                let _ = fwd_send.finish();
                return;
            }
            serve_tcp_forward(so, fwd_send, fwd_recv, ss).await;
        });
    }
    vlog!(
        1,
        "[etrs] bulk TCP connection from {} ended (reason={:?})",
        peer,
        conn.close_reason()
    );
    active_conns.clear_bulk_tcp_if_id(conn_id).await;
}

// ── Forward helpers (server side) ────────────────────────────────────────────

async fn pipe_tcp_quic(
    stream: tokio::net::TcpStream,
    mut quic_send: quinn::SendStream,
    mut quic_recv: quinn::RecvStream,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut tcp_r, mut tcp_w) = stream.into_split();

    let mut t1 = tokio::spawn(async move {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match tcp_r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if quic_send.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = quic_send.finish();
    });

    let mut t2 = tokio::spawn(async move {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match quic_recv.read(&mut buf).await {
                Ok(None) | Err(_) => break,
                Ok(Some(0)) => continue,
                Ok(Some(n)) => {
                    if tcp_w.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = tcp_w.shutdown().await;
    });

    tokio::select! {
        _ = &mut t1 => {}
        _ = &mut t2 => {}
    }
    t1.abort();
    t2.abort();
}

async fn serve_tcp_forward(
    so: StreamOpen,
    quic_send: quinn::SendStream,
    quic_recv: quinn::RecvStream,
    _session: Arc<Mutex<SessionState>>,
) {
    let addr = format!("{}:{}", so.remote_host, so.remote_port);
    let tcp = match etr::forward::connect_tcp_preferred(&addr, addr_pref()).await {
        Ok(s) => s,
        Err(e) => {
            vlog!(1, "[etrs] TCP connect to {addr} failed: {e}");
            let mut qs = quic_send;
            let _ = qs.finish();
            return;
        }
    };
    let _ = tcp.set_nodelay(true);
    vlog!(2, "[etrs] TCP forward → {addr}");
    pipe_tcp_quic(tcp, quic_send, quic_recv).await;
    vlog!(2, "[etrs] TCP forward to {addr} closed");
}

/// Accept connections on a remote TCP port and forward each one back to the client via QUIC.
///
/// `gateway` mirrors the client's `-g` / `--gateway-ports` flag: when `true`, the listener
/// binds a dual-stack `[::]` socket (all interfaces); when `false` it binds the loopback
/// pair `127.0.0.1` + `[::1]`, or whatever the spec's explicit bind address specifies.
async fn run_tcp_reverse_listener(
    spec: etr::forward::ForwardSpec,
    active_conns: Arc<ActiveConns>,
    gateway: bool,
) {
    use tokio::net::TcpListener;

    let bind_addrs = spec.get_bind_addresses(gateway);
    let mut listeners = Vec::new();
    for addr in &bind_addrs {
        let target = format!("{addr}:{}", spec.local_port);
        match TcpListener::bind(&target).await {
            Ok(l) => listeners.push(l),
            Err(e) => {
                vlog!(1, "[etrs] reverse TCP bind to {target} failed: {e}");
            }
        }
    }

    if listeners.is_empty() {
        vlog!(
            1,
            "[etrs] cannot bind reverse TCP port {} on any of {:?}",
            spec.local_port,
            bind_addrs
        );
        return;
    }

    vlog!(
        1,
        "[etrs] reverse TCP forwarding listening on port {}",
        spec.local_port
    );

    let run_loop = |listener: TcpListener,
                    active_conns: Arc<ActiveConns>,
                    spec: etr::forward::ForwardSpec| async move {
        loop {
            let (tcp_stream, peer) = match listener.accept().await {
                Ok(s) => s,
                Err(e) => {
                    vlog!(1, "[etrs] reverse TCP accept error: {e}");
                    break;
                }
            };
            vlog!(2, "[etrs] reverse TCP connection from {peer}");
            let active_conns = Arc::clone(&active_conns);
            let spec = spec.clone();
            tokio::spawn(async move {
                let Some(conn) = active_conns.tcp_forward().await else {
                    return;
                };
                let (mut quic_send, quic_recv) = match conn.open_bi().await {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let env = Envelope {
                    payload: Some(Payload::StreamOpen(StreamOpen {
                        stream_id: 0,
                        stream_type: etr::protocol::StreamType::PortForward as i32,
                        remote_host: spec.remote_host.clone(),
                        remote_port: spec.remote_port as u32,
                        forward_proto: ForwardProto::Tcp as i32,
                    })),
                };
                if quic_send.write_all(&[TAG_FORWARD]).await.is_err() {
                    return;
                }
                if quic::write_msg(&mut quic_send, &env).await.is_err() {
                    return;
                }
                pipe_tcp_quic(tcp_stream, quic_send, quic_recv).await;
            });
        }
    };

    let mut join_handles = Vec::new();
    for listener in listeners {
        join_handles.push(tokio::spawn(run_loop(
            listener,
            Arc::clone(&active_conns),
            spec.clone(),
        )));
    }

    for h in join_handles {
        let _ = h.await;
    }
}

/// Accept datagrams on a remote UDP port and forward each one back to the client via QUIC.
///
/// `gateway` mirrors the client's `-g` / `--gateway-ports` flag: when `true`, the listener
/// binds a dual-stack `[::]` socket (all interfaces); when `false` it binds the loopback
/// pair `127.0.0.1` + `[::1]`, or whatever the spec's explicit bind address specifies.
async fn run_udp_reverse_listener(
    spec: etr::forward::ForwardSpec,
    active_conns: Arc<ActiveConns>,
    gateway: bool,
) {
    use tokio::net::UdpSocket;

    let bind_addrs = spec.get_bind_addresses(gateway);
    let mut sockets = Vec::new();
    for addr in &bind_addrs {
        let target = format!("{addr}:{}", spec.local_port);
        match UdpSocket::bind(&target).await {
            Ok(s) => sockets.push(s),
            Err(e) => {
                vlog!(1, "[etrs] reverse UDP bind to {target} failed: {e}");
            }
        }
    }

    if sockets.is_empty() {
        vlog!(
            1,
            "[etrs] cannot bind reverse UDP port {} on any of {:?}",
            spec.local_port,
            bind_addrs
        );
        return;
    }

    vlog!(
        1,
        "[etrs] reverse UDP forwarding listening on port {}",
        spec.local_port
    );

    let mut join_handles = Vec::new();
    for socket in sockets {
        join_handles.push(tokio::spawn(run_udp_reverse_listener_socket(
            socket,
            spec.clone(),
            Arc::clone(&active_conns),
        )));
    }

    for h in join_handles {
        let _ = h.await;
    }
}

/// Drive a single UDP reverse-forward socket: receive datagrams from external senders,
/// multiplex them onto a shared QUIC stream toward the client, and route reply datagrams
/// from the client back to the correct sender using the `peer_addr/peer_port` embedded
/// in each reply envelope.
///
/// One instance of this function runs per bound socket (i.e. per address returned by
/// `spec.get_bind_addresses`).  `active_conns` is shared across all sockets for the same
/// spec so that reconnect does not interrupt the listen loop.
async fn run_udp_reverse_listener_socket(
    socket: tokio::net::UdpSocket,
    spec: etr::forward::ForwardSpec,
    active_conns: Arc<ActiveConns>,
) {
    let socket = Arc::new(socket);
    let current_quic_tx: Arc<Mutex<Option<quinn::SendStream>>> = Arc::new(Mutex::new(None));
    let last_conn_id: Arc<std::sync::Mutex<Option<quinn::Connection>>> =
        Arc::new(std::sync::Mutex::new(None));

    let socket_recv = Arc::clone(&socket);
    let active_conns_recv = Arc::clone(&active_conns);
    let current_quic_tx_recv = Arc::clone(&current_quic_tx);
    let last_conn_id_recv = Arc::clone(&last_conn_id);
    let spec_recv = spec.clone();

    tokio::spawn(async move {
        let mut buf = vec![0u8; 65535];
        while let Ok((n, src)) = socket_recv.recv_from(&mut buf).await {
            vlog!(3, "[etrs] UDP reverse fwd received {n} bytes from {src}");

            let conn = match active_conns_recv.primary().await {
                Some(c) => c,
                None => {
                    vlog!(2, "[etrs] UDP reverse fwd: primary connection is None");
                    continue;
                }
            };

            let mut current_tx = current_quic_tx_recv.lock().await;
            let mut need_new_stream = current_tx.is_none();
            if !need_new_stream {
                let last_c = last_conn_id_recv.lock().unwrap();
                if let Some(ref lc) = *last_c {
                    if lc.stable_id() != conn.stable_id() {
                        need_new_stream = true;
                    }
                } else {
                    need_new_stream = true;
                }
            }

            if need_new_stream {
                vlog!(2, "[etrs] UDP reverse fwd: opening new QUIC stream");
                let (mut tx, rx) = match conn.open_bi().await {
                    Ok(s) => s,
                    Err(e) => {
                        vlog!(1, "[etrs] UDP reverse fwd: open_bi failed: {e}");
                        continue;
                    }
                };
                let env = Envelope {
                    payload: Some(Payload::StreamOpen(StreamOpen {
                        stream_id: 0,
                        stream_type: etr::protocol::StreamType::PortForward as i32,
                        remote_host: spec_recv.remote_host.clone(),
                        remote_port: spec_recv.remote_port as u32,
                        forward_proto: ForwardProto::Udp as i32,
                    })),
                };
                if tx.write_all(&[TAG_FORWARD]).await.is_ok()
                    && quic::write_msg(&mut tx, &env).await.is_ok()
                {
                    *current_tx = Some(tx);
                    *last_conn_id_recv.lock().unwrap() = Some(conn.clone());
                    vlog!(2, "[etrs] UDP reverse fwd: stream opened and header sent");

                    let socket_send = Arc::clone(&socket_recv);
                    let mut rx = rx;
                    tokio::spawn(async move {
                        vlog!(3, "[etrs] UDP reverse fwd: rx reader task started");
                        while let Ok(Some(env)) = quic::read_msg(&mut rx).await {
                            if let Some(Payload::UdpDatagram(dg)) = env.payload
                                // Shared with the client's `-L` path so both sides agree on what
                                // a routable peer is. It also rejects a port above 65535, which
                                // the previous `dg.peer_port as u16` silently truncated into a
                                // plausible-looking port rather than dropping.
                                && let Some(addr) =
                                    etr::forward::datagram_peer_addr(&dg.peer_addr, dg.peer_port)
                            {
                                vlog!(
                                    3,
                                    "[etrs] UDP reverse fwd rx: sending reply of {} bytes to {addr}",
                                    dg.data.len()
                                );
                                let _ = socket_send.send_to(&dg.data, addr).await;
                            }
                        }
                        vlog!(3, "[etrs] UDP reverse fwd rx: rx reader task ended");
                    });
                } else {
                    vlog!(1, "[etrs] UDP reverse fwd: failed to write tag/header");
                    continue;
                }
            }

            if let Some(ref mut tx) = *current_tx {
                let env = Envelope {
                    payload: Some(Payload::UdpDatagram(UdpDatagram {
                        peer_addr: src.ip().to_string(),
                        peer_port: src.port() as u32,
                        data: buf[..n].to_vec(),
                    })),
                };
                if quic::write_msg(tx, &env).await.is_err() {
                    vlog!(1, "[etrs] UDP reverse fwd: failed to write msg to stream");
                    *current_tx = None;
                } else {
                    vlog!(3, "[etrs] UDP reverse fwd: forwarded datagram of {n} bytes");
                }
            }
        }
    });
}

async fn serve_udp_forward(
    so: StreamOpen,
    mut quic_send: quinn::SendStream,
    mut quic_recv: quinn::RecvStream,
    _session: Arc<Mutex<SessionState>>,
) {
    use std::collections::HashMap;
    use std::time::Instant;
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc;

    // Resolve the remote host once so every per-sender socket uses the same family.
    let remote_addr_str = format!("{}:{}", so.remote_host, so.remote_port);
    let remote_addr: std::net::SocketAddr =
        match etr::forward::resolve_udp_target(&remote_addr_str, addr_pref()).await {
            Some(a) => a,
            None => {
                vlog!(1, "[etrs] UDP forward: cannot resolve {remote_addr_str}");
                let _ = quic_send.finish();
                return;
            }
        };
    let remote_addr_log = remote_addr.to_string();
    let bind_addr = if remote_addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    vlog!(2, "[etrs] UDP forward → {remote_addr}");

    // Each local sender (peer_addr:peer_port) gets its own ephemeral UDP socket so
    // that remote replies arrive on a distinct source port and can be routed back to
    // the correct sender without any last-sender state.
    const SENDER_IDLE: Duration = Duration::from_secs(30);

    // Channel: per-sender reply tasks write here; one collector task drains to quic_send
    // (avoids concurrent writes to the single SendStream).
    let (reply_tx, mut reply_rx) = mpsc::channel::<Envelope>(256);

    let mut reply_task = tokio::spawn(async move {
        while let Some(env) = reply_rx.recv().await {
            if quic::write_msg(&mut quic_send, &env).await.is_err() {
                break;
            }
        }
    });

    // QUIC → remote UDP, with per-sender socket demux.
    let mut send_task = tokio::spawn(async move {
        // Local map — only this task accesses it, so no locking needed.
        let mut sender_map: HashMap<(String, u32), (Arc<UdpSocket>, Instant, AbortOnDrop)> =
            HashMap::new();

        while let Ok(Some(env)) = quic::read_msg(&mut quic_recv).await {
            if let Some(Payload::UdpDatagram(dg)) = env.payload {
                if dg.peer_addr.is_empty() {
                    continue;
                }
                let key = (dg.peer_addr.clone(), dg.peer_port);
                let now = Instant::now();

                // Evict sockets idle longer than SENDER_IDLE.
                sender_map.retain(|_, (_, last, _)| now.duration_since(*last) < SENDER_IDLE);

                let socket = if let Some((sock, last, _)) = sender_map.get_mut(&key) {
                    *last = now;
                    Arc::clone(sock)
                } else {
                    // New sender: bind a fresh ephemeral socket before evicting any LRU entry.
                    let sock = match UdpSocket::bind(bind_addr).await {
                        Ok(s) => Arc::new(s),
                        Err(e) => {
                            vlog!(
                                1,
                                "[etrs] UDP forward: bind failed for sender {}: {e}",
                                key.0
                            );
                            continue;
                        }
                    };
                    if sender_map.len() >= etr::forward::MAX_UDP_SENDERS
                        && let Some(oldest_key) = sender_map
                            .iter()
                            .min_by_key(|(_, (_, last, _))| *last)
                            .map(|(k, _)| k.clone())
                    {
                        sender_map.remove(&oldest_key);
                    }

                    // Spawn a reply task: reads remote replies and routes them back to
                    // this specific sender via the shared channel.
                    let peer_addr = key.0.clone();
                    let peer_port = key.1;
                    let sock_r = Arc::clone(&sock);
                    let tx = reply_tx.clone();
                    let reader_handle = tokio::spawn(async move {
                        let mut buf = vec![0u8; 65535];
                        while let Ok(Ok((n, _))) =
                            tokio::time::timeout(SENDER_IDLE, sock_r.recv_from(&mut buf)).await
                        {
                            let env = Envelope {
                                payload: Some(Payload::UdpDatagram(UdpDatagram {
                                    peer_addr: peer_addr.clone(),
                                    peer_port,
                                    data: buf[..n].to_vec(),
                                })),
                            };
                            if tx.send(env).await.is_err() {
                                break;
                            }
                        }
                    });
                    sender_map.insert(
                        key.clone(),
                        (Arc::clone(&sock), now, AbortOnDrop(reader_handle)),
                    );

                    sock
                };

                let _ = socket.send_to(&dg.data, &remote_addr).await;
            }
        }
    });

    tokio::select! {
        _ = &mut reply_task => {}
        _ = &mut send_task  => {}
    }
    reply_task.abort();
    send_task.abort();
    vlog!(2, "[etrs] UDP forward to {remote_addr_log} closed");
}

// ── Helpers ───────────────────────────────────────────────────────────────────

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

/// Atomically locate and bind a free X11 display number in `10..100`, returning the bound
/// Unix domain socket listener (mode `0600`, when `/tmp/.X11-unix` is present and trusted) and
/// loopback TCP listeners without a TOCTOU gap or unlinking pre-existing sockets.
#[cfg(unix)]
fn bind_free_x11_display() -> Option<(
    u16,
    Option<tokio::net::UnixListener>,
    Vec<tokio::net::TcpListener>,
)> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

    let x11_dir = std::path::Path::new("/tmp/.X11-unix");
    let euid = nix::unistd::geteuid().as_raw();
    if euid == 0
        && let Err(e) = std::fs::symlink_metadata(x11_dir)
        && e.kind() == io::ErrorKind::NotFound
        && std::fs::DirBuilder::new()
            .mode(0o1777)
            .create(x11_dir)
            .is_ok()
        && let Ok(dir_file) = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
            .open(x11_dir)
    {
        let _ = dir_file.set_permissions(std::fs::Permissions::from_mode(0o1777));
    }
    let can_use_unix_socket = match std::fs::symlink_metadata(x11_dir) {
        Ok(dir_meta) => {
            let dir_uid = dir_meta.uid();
            let dir_mode = dir_meta.mode();
            let is_safe_dir = dir_meta.is_dir()
                && !dir_meta.file_type().is_symlink()
                && ((dir_uid == 0 && (dir_mode & 0o1000) != 0)
                    || (dir_uid == euid && (dir_mode & 0o077) == 0));
            if !is_safe_dir {
                eprintln!(
                    "[etrs] X11: /tmp/.X11-unix has untrusted ownership or permissions; using TCP loopback only"
                );
            }
            is_safe_dir
        }
        Err(_) => {
            vlog!(
                1,
                "[etrs] X11: /tmp/.X11-unix is not present; using TCP loopback only"
            );
            false
        }
    };

    for d in 10..100 {
        let socket_path = format!("/tmp/.X11-unix/X{d}");
        if std::fs::symlink_metadata(&socket_path).is_ok() {
            continue;
        }
        let target_v4 = format!("127.0.0.1:{}", 6000 + d);
        let Ok(std_v4) = std::net::TcpListener::bind(&target_v4) else {
            continue;
        };
        if std_v4.set_nonblocking(true).is_err() {
            continue;
        }
        let Ok(tokio_v4) = tokio::net::TcpListener::from_std(std_v4) else {
            continue;
        };

        let mut tcp_listeners = vec![tokio_v4];
        let target_v6 = format!("[::1]:{}", 6000 + d);
        match std::net::TcpListener::bind(&target_v6) {
            Ok(std_v6) => {
                if std_v6.set_nonblocking(true).is_err() {
                    continue;
                }
                let Ok(tokio_v6) = tokio::net::TcpListener::from_std(std_v6) else {
                    continue;
                };
                tcp_listeners.push(tokio_v6);
            }
            Err(e)
                if e.kind() == io::ErrorKind::AddrNotAvailable
                    || e.raw_os_error() == Some(nix::libc::EAFNOSUPPORT) =>
            {
                // IPv6 loopback is disabled on this host; IPv4 + Unix socket is sufficient.
            }
            Err(_) => {
                // IPv6 port is already in use (or otherwise unavailable for this display);
                // skip display `d` so `localhost:{d}.0` cannot route to another owner's `[::1]`.
                continue;
            }
        }

        let unix_listener = if can_use_unix_socket {
            // Bind the Unix domain socket directly without `remove_file`, so we never unlink a
            // socket owned by another process, then tighten permissions to 0600.
            let Ok(listener) = tokio::net::UnixListener::bind(&socket_path) else {
                continue;
            };
            let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
            Some(listener)
        } else {
            None
        };
        return Some((d, unix_listener, tcp_listeners));
    }
    None
}

struct X11Cleanup {
    display_num: u16,
    has_unix_socket: bool,
}

impl Drop for X11Cleanup {
    fn drop(&mut self) {
        let d = self.display_num;
        if self.has_unix_socket {
            let socket_path = format!("/tmp/.X11-unix/X{d}");
            std::fs::remove_file(&socket_path).ok();
        }
        let _ = std::process::Command::new("xauth")
            .arg("remove")
            .arg(format!("localhost/unix:{d}"))
            .status();
        let _ = std::process::Command::new("xauth")
            .arg("remove")
            .arg(format!("localhost:{d}"))
            .status();
        vlog!(1, "[etrs] X11: cleaned up display {d}");
    }
}

async fn process_x11_setup<S>(
    mut stream: S,
    fake_cookie: &[u8],
    real_cookie: &[u8],
) -> io::Result<(S, Vec<u8>)>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; 12];
    stream.read_exact(&mut header).await?;

    let byte_order = header[0];
    let is_little = byte_order == 0x6c;

    let name_len = if is_little {
        u16::from_le_bytes([header[6], header[7]])
    } else {
        u16::from_be_bytes([header[6], header[7]])
    } as usize;

    let data_len = if is_little {
        u16::from_le_bytes([header[8], header[9]])
    } else {
        u16::from_be_bytes([header[8], header[9]])
    } as usize;

    let name_len_padded = (name_len + 3) & !3;
    let data_len_padded = (data_len + 3) & !3;

    let mut name_buf = vec![0u8; name_len_padded];
    stream.read_exact(&mut name_buf).await?;

    let mut data_buf = vec![0u8; data_len_padded];
    stream.read_exact(&mut data_buf).await?;

    if fake_cookie.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "X11 forwarding requires a non-empty server auth cookie",
        ));
    }
    if data_len < fake_cookie.len() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "X11 auth cookie too short",
        ));
    }
    let client_cookie = &data_buf[..fake_cookie.len()];
    if !quic::constant_time_eq(client_cookie, fake_cookie) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "X11 auth cookie mismatch",
        ));
    }

    let mut setup_block = Vec::new();
    if real_cookie.is_empty() {
        let mut new_header = header;
        new_header[6] = 0;
        new_header[7] = 0;
        new_header[8] = 0;
        new_header[9] = 0;
        setup_block.extend_from_slice(&new_header);
    } else {
        let proto_name = b"MIT-MAGIC-COOKIE-1";
        let name_len = proto_name.len();
        let name_len_padded = (name_len + 3) & !3;
        let mut new_name_buf = vec![0u8; name_len_padded];
        new_name_buf[..name_len].copy_from_slice(proto_name);

        let data_len = real_cookie.len();
        let data_len_padded = (data_len + 3) & !3;
        let mut new_data_buf = vec![0u8; data_len_padded];
        new_data_buf[..data_len].copy_from_slice(real_cookie);

        let mut new_header = header;
        if is_little {
            new_header[6..8].copy_from_slice(&(name_len as u16).to_le_bytes());
            new_header[8..10].copy_from_slice(&(data_len as u16).to_le_bytes());
        } else {
            new_header[6..8].copy_from_slice(&(name_len as u16).to_be_bytes());
            new_header[8..10].copy_from_slice(&(data_len as u16).to_be_bytes());
        }

        setup_block.extend_from_slice(&new_header);
        setup_block.extend_from_slice(&new_name_buf);
        setup_block.extend_from_slice(&new_data_buf);
    }

    Ok((stream, setup_block))
}

async fn forward_x11_connection<S>(stream: S, setup_block: Vec<u8>, conn: quinn::Connection)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut quic_send, quic_recv) = match conn.open_bi().await {
        Ok(s) => s,
        Err(_) => return,
    };
    if quic_send.write_all(&[TAG_FORWARD]).await.is_err() {
        return;
    }
    let env = Envelope {
        payload: Some(Payload::StreamOpen(StreamOpen {
            stream_id: 0,
            stream_type: etr::protocol::StreamType::X11 as i32,
            remote_host: String::new(),
            remote_port: 0,
            forward_proto: ForwardProto::Tcp as i32,
        })),
    };
    if quic::write_msg(&mut quic_send, &env).await.is_err() {
        return;
    }
    if quic_send.write_all(&setup_block).await.is_err() {
        return;
    }
    pipe_generic_quic(stream, quic_send, quic_recv).await;
}

async fn pipe_generic_quic<S>(
    stream: S,
    mut quic_send: quinn::SendStream,
    mut quic_recv: quinn::RecvStream,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut r, mut w) = tokio::io::split(stream);

    let mut t1 = tokio::spawn(async move {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if quic_send.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = quic_send.finish();
    });

    let mut t2 = tokio::spawn(async move {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            match quic_recv.read(&mut buf).await {
                Ok(None) | Err(_) => break,
                Ok(Some(0)) => continue,
                Ok(Some(n)) => {
                    if w.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = w.shutdown().await;
    });

    tokio::select! {
        _ = &mut t1 => {}
        _ = &mut t2 => {}
    }
    t1.abort();
    t2.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_defaults() {
        let cli = Cli::try_parse_from(["etrs"]).unwrap();
        assert_eq!(cli.port, 0);
        // `-b` now defaults at use time rather than in clap, so that `-4` can
        // change the default without overriding an explicit `-b`.
        assert_eq!(cli.bind, None);
        assert_eq!(cli.verbose, 0);
        assert!(!cli.prefer_ipv4);
        assert!(!cli.prefer_ipv6);
    }

    #[test]
    fn test_cli_explicit_bind_is_preserved() {
        let cli = Cli::try_parse_from(["etrs", "-b", "127.0.0.1"]).unwrap();
        assert_eq!(cli.bind.as_deref(), Some("127.0.0.1"));
    }

    #[test]
    fn test_cli_prefer_ipv4_flag() {
        let cli = Cli::try_parse_from(["etrs", "-4"]).unwrap();
        assert!(cli.prefer_ipv4);
        assert!(!cli.prefer_ipv6);
        assert_eq!(
            AddrPref::from_flags(cli.prefer_ipv4, cli.prefer_ipv6),
            AddrPref::Ipv4
        );
    }

    #[test]
    fn test_cli_prefer_ipv6_long_flag() {
        let cli = Cli::try_parse_from(["etrs", "--prefer-ipv6"]).unwrap();
        assert!(cli.prefer_ipv6);
        assert_eq!(
            AddrPref::from_flags(cli.prefer_ipv4, cli.prefer_ipv6),
            AddrPref::Ipv6
        );
    }

    #[test]
    fn test_cli_rejects_both_families() {
        assert!(Cli::try_parse_from(["etrs", "-4", "-6"]).is_err());
    }

    /// `-4` supplies a default bind, it does not override an explicit `-b`.
    /// Calls the shipped [`effective_bind_ip`], not a copy of its logic.
    #[test]
    fn test_bind_default_follows_preference() {
        let plain = Cli::try_parse_from(["etrs"]).unwrap();
        assert_eq!(
            effective_bind_ip(plain.bind.as_deref(), AddrPref::Auto),
            "[::]"
        );

        let v4 = Cli::try_parse_from(["etrs", "-4"]).unwrap();
        assert_eq!(
            effective_bind_ip(v4.bind.as_deref(), AddrPref::Ipv4),
            "0.0.0.0"
        );

        // IPv6 keeps the dual-stack wildcard, which serves IPv4 clients too.
        let v6 = Cli::try_parse_from(["etrs", "-6"]).unwrap();
        assert_eq!(
            effective_bind_ip(v6.bind.as_deref(), AddrPref::Ipv6),
            "[::]"
        );

        let explicit = Cli::try_parse_from(["etrs", "-4", "-b", "192.0.2.1"]).unwrap();
        assert_eq!(
            effective_bind_ip(explicit.bind.as_deref(), AddrPref::Ipv4),
            "192.0.2.1"
        );
    }

    #[test]
    fn test_bootstrap_line_parsing_covers_every_prefix() {
        assert_eq!(
            parse_bootstrap_line("KEY=VALUE"),
            BootstrapLine::Env("KEY=VALUE".to_string())
        );
        assert_eq!(
            parse_bootstrap_line("ETRCMD:btop -1"),
            BootstrapLine::Command("btop -1".to_string())
        );
        assert_eq!(parse_bootstrap_line("ETRX11:true"), BootstrapLine::X11);
        assert_eq!(
            parse_bootstrap_line("ETRPREFER:4"),
            BootstrapLine::Prefer(AddrPref::Ipv4)
        );
        assert_eq!(
            parse_bootstrap_line("ETRPREFER:6"),
            BootstrapLine::Prefer(AddrPref::Ipv6)
        );
        // A value this server does not know must not select a family.
        assert_eq!(
            parse_bootstrap_line("ETRPREFER:9"),
            BootstrapLine::Prefer(AddrPref::Auto)
        );
        // An unknown ETR* line is treated as env, and dropped later for want of
        // an `=` — the forward-compatibility rule PROTOCOL.md §2 states.
        assert_eq!(
            parse_bootstrap_line("ETRFUTURE:x"),
            BootstrapLine::Env("ETRFUTURE:x".to_string())
        );
        assert_eq!(
            parse_bootstrap_line("ETRRECONNECTTIMEOUT:0"),
            BootstrapLine::ReconnectTimeout(Some(0))
        );
        assert_eq!(
            parse_bootstrap_line("ETRRECONNECTTIMEOUT:7200"),
            BootstrapLine::ReconnectTimeout(Some(7200))
        );
        assert_eq!(
            parse_bootstrap_line("ETRRECONNECTTIMEOUT:invalid"),
            BootstrapLine::ReconnectTimeout(None)
        );
        assert_eq!(
            parse_bootstrap_line("ETRCONNECTTIMEOUT:120"),
            BootstrapLine::ConnectTimeout(Some(120))
        );
        assert_eq!(
            parse_bootstrap_line("ETRCONNECTTIMEOUT:0"),
            BootstrapLine::ConnectTimeout(Some(0))
        );
    }

    #[test]
    fn test_bootstrap_timeout_lines_do_not_leak_into_env() {
        let (extra_env, _, _, _) = drive_bootstrap(&[
            "KEY=VALUE",
            "ETRRECONNECTTIMEOUT:7200",
            "ETRCONNECTTIMEOUT:120",
            "ETRRECONNECTTIMEOUT:invalid",
            "OTHER=foo",
        ]);
        assert_eq!(extra_env, vec!["KEY=VALUE", "OTHER=foo"]);
    }

    /// A client's `ETRPREFER:` wins over the server's own flag; a client that
    /// sends none (any release before this one) leaves the server's flag intact.
    #[test]
    fn test_client_preference_overrides_server_default() {
        let from_old_client = AddrPref::Auto;
        assert_eq!(from_old_client.or(AddrPref::Ipv6), AddrPref::Ipv6);

        let BootstrapLine::Prefer(client) = parse_bootstrap_line("ETRPREFER:4") else {
            panic!("ETRPREFER: must parse as a preference");
        };
        assert_eq!(
            client.or(AddrPref::Ipv6),
            AddrPref::Ipv4,
            "a client's ETRPREFER must beat the server's own flag"
        );
    }

    #[test]
    fn test_cli_verbose_count() {
        let cli = Cli::try_parse_from(["etrs", "-vvv"]).unwrap();
        assert_eq!(cli.verbose, 3);
    }

    #[test]
    fn test_cli_custom_port() {
        let cli = Cli::try_parse_from(["etrs", "--port", "3000"]).unwrap();
        assert_eq!(cli.port, 3000);
    }

    #[test]
    fn test_cli_help_valid() {
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        assert!(help.contains("--port"));
        assert!(help.contains("--bind"));
    }

    #[test]
    fn test_hex_decode() {
        assert_eq!(hex_decode("deadbeef"), Some(vec![0xde, 0xad, 0xbe, 0xef]));
        assert_eq!(hex_decode("odd"), None);
        assert_eq!(hex_decode("zz"), None);
    }

    #[test]
    fn test_cli_log_path() {
        let cli = Cli::try_parse_from(["etrs", "--log-path", "/tmp/server.log"]).unwrap();
        assert_eq!(
            cli.log_path,
            Some(std::path::PathBuf::from("/tmp/server.log"))
        );
    }

    #[test]
    fn test_completions_parsed() {
        for shell in ["bash", "zsh", "fish", "elvish", "power-shell", "nushell"] {
            let cli = Cli::try_parse_from(["etrs", "--completions", shell]).unwrap();
            assert!(cli.completions.is_some(), "expected Some for shell={shell}");
        }
    }

    #[test]
    fn test_completions_help_present() {
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        assert!(help.contains("--completions"));
    }

    #[test]
    fn test_reconnect_timeout_flag() {
        let cli = Cli::try_parse_from(["etrs", "--reconnect-timeout", "3600"]).unwrap();
        assert_eq!(cli.reconnect_timeout, Some(3600));
    }

    #[test]
    fn test_reconnect_timeout_default_is_none() {
        let cli = Cli::try_parse_from(["etrs"]).unwrap();
        assert!(cli.reconnect_timeout.is_none());
    }

    #[test]
    fn test_reconnect_timeout_env_var() {
        assert_eq!(
            resolve_timeout_secs(
                None,
                None,
                Some("7200"),
                Some(3600),
                DEFAULT_RECONNECT_TIMEOUT_SECS
            ),
            7200,
            "env var must beat config value"
        );
        assert_eq!(
            resolve_timeout_secs(
                None,
                Some(5400),
                Some("7200"),
                Some(3600),
                DEFAULT_RECONNECT_TIMEOUT_SECS
            ),
            5400,
            "client bootstrap override must beat env var"
        );
        assert_eq!(
            resolve_timeout_secs(
                Some(900),
                Some(5400),
                Some("7200"),
                Some(3600),
                DEFAULT_RECONNECT_TIMEOUT_SECS
            ),
            900,
            "server CLI flag must beat client override and env var"
        );
        assert_eq!(
            resolve_timeout_secs(
                None,
                None,
                Some("not-a-number"),
                Some(3600),
                DEFAULT_RECONNECT_TIMEOUT_SECS
            ),
            3600,
            "invalid env var falls back to config"
        );
        assert_eq!(
            resolve_timeout_secs(None, None, None, None, DEFAULT_RECONNECT_TIMEOUT_SECS),
            345_600,
            "default is 345600s (96h / 4 days)"
        );
        assert_eq!(timeout_from_secs(0), None, "0 means infinite (forever)");
        assert_eq!(
            timeout_from_secs(345_600),
            Some(Duration::from_secs(345_600))
        );
    }

    #[test]
    fn test_connect_and_signal_timeout_resolution() {
        assert_eq!(
            resolve_timeout_secs(None, None, None, None, DEFAULT_CONNECT_TIMEOUT_SECS),
            60
        );
        assert_eq!(
            resolve_timeout_secs(
                Some(15),
                Some(30),
                Some("45"),
                Some(90),
                DEFAULT_CONNECT_TIMEOUT_SECS
            ),
            15
        );
        assert_eq!(
            resolve_timeout_secs(
                None,
                Some(0),
                Some("45"),
                Some(90),
                DEFAULT_CONNECT_TIMEOUT_SECS
            ),
            0
        );
        assert_eq!(timeout_from_secs(0), None);
        assert_eq!(timeout_from_secs(60), Some(Duration::from_secs(60)));

        assert_eq!(resolve_signal_timeout(None, None, None), Duration::ZERO);
        assert_eq!(
            resolve_signal_timeout(None, Some("120"), Some(60)),
            Duration::from_secs(120)
        );
        assert_eq!(
            resolve_signal_timeout(Some(30), Some("120"), Some(60)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn test_reconnect_timeout_help_present() {
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        assert!(help.contains("--reconnect-timeout"));
        assert!(help.contains("--connect-timeout"));
        assert!(help.contains("--signal-timeout"));
        assert!(help.contains("--list"));
        assert!(help.contains("--clean"));
        assert!(help.contains("--older-than"));
    }

    #[test]
    fn test_new_cli_flags_and_constraints() {
        let cli =
            Cli::try_parse_from(["etrs", "--connect-timeout", "120", "--signal-timeout", "30"])
                .unwrap();
        assert_eq!(cli.connect_timeout, Some(120));
        assert_eq!(cli.signal_timeout, Some(30));

        let list_cli = Cli::try_parse_from(["etrs", "--list"]).unwrap();
        assert!(list_cli.list);
        assert!(!list_cli.clean);

        let clean_cli = Cli::try_parse_from(["etrs", "--clean", "--older-than", "60"]).unwrap();
        assert!(clean_cli.clean);
        assert_eq!(clean_cli.older_than, Some(60));

        assert!(Cli::try_parse_from(["etrs", "--list", "--clean"]).is_err());
        assert!(Cli::try_parse_from(["etrs", "--older-than", "60"]).is_err());
    }

    /// Drive the shipped [`parse_bootstrap_line`] over a whole line sequence,
    /// the way `run_server` does, and return what the server would end up with.
    fn drive_bootstrap(lines: &[&str]) -> (Vec<String>, Option<String>, bool, AddrPref) {
        let mut extra_env = Vec::new();
        let mut remote_command = None;
        let mut x11_enabled = false;
        let mut client_pref = AddrPref::Auto;
        for l in lines {
            match parse_bootstrap_line(l) {
                BootstrapLine::Command(c) => remote_command = Some(c),
                BootstrapLine::X11 => x11_enabled = true,
                BootstrapLine::Prefer(p) => client_pref = p,
                BootstrapLine::ReconnectTimeout(_) | BootstrapLine::ConnectTimeout(_) => {}
                BootstrapLine::Env(kv) => extra_env.push(kv),
            }
        }
        (extra_env, remote_command, x11_enabled, client_pref)
    }

    #[test]
    #[allow(clippy::type_complexity)]
    fn test_etrcmd_line_parsing() {
        let (extra_env, remote_command, ..) =
            drive_bootstrap(&["KEY=VALUE", "ETRCMD:distrobox -- btop", "OTHER=foo"]);
        assert_eq!(remote_command.as_deref(), Some("distrobox -- btop"));
        assert_eq!(extra_env, vec!["KEY=VALUE", "OTHER=foo"]);
    }

    #[test]
    fn test_etrcmd_absent_yields_none() {
        let (_, remote_command, ..) = drive_bootstrap(&["KEY=VALUE"]);
        assert!(remote_command.is_none());
    }

    #[test]
    fn test_etrx11_line_parsing() {
        let (extra_env, _, x11_enabled, _) =
            drive_bootstrap(&["KEY=VALUE", "ETRX11:true", "OTHER=foo"]);
        assert!(x11_enabled);
        assert_eq!(extra_env, vec!["KEY=VALUE", "OTHER=foo"]);
    }

    #[test]
    fn test_etrprefer_line_does_not_leak_into_the_environment() {
        let (extra_env, _, _, client_pref) =
            drive_bootstrap(&["KEY=VALUE", "ETRPREFER:6", "OTHER=foo"]);
        assert_eq!(client_pref, AddrPref::Ipv6);
        assert_eq!(
            extra_env,
            vec!["KEY=VALUE", "OTHER=foo"],
            "ETRPREFER must never reach the remote shell's environment"
        );
    }

    #[test]
    fn test_bootstrap_without_etrprefer_leaves_preference_auto() {
        // What every etr release before this one sends.
        let (_, _, _, client_pref) = drive_bootstrap(&["KEY=VALUE", "ETRCMD:true"]);
        assert_eq!(client_pref, AddrPref::Auto);
    }

    #[tokio::test]
    async fn test_process_x11_setup_empty_real_cookie() {
        let mut input = vec![0x6cu8, 0, 11, 0, 0, 0];
        input.extend_from_slice(&(18u16.to_le_bytes()));
        input.extend_from_slice(&(16u16.to_le_bytes()));
        input.extend_from_slice(&[0, 0]);

        let proto_name = b"MIT-MAGIC-COOKIE-1";
        input.extend_from_slice(proto_name);
        input.extend_from_slice(&[0, 0]);

        let fake_cookie = [7u8; 16];
        input.extend_from_slice(&fake_cookie);

        let cursor = std::io::Cursor::new(input);
        let (_, setup_block) = process_x11_setup(cursor, &fake_cookie, &[]).await.unwrap();

        assert_eq!(setup_block.len(), 12);
        assert_eq!(setup_block[0], 0x6c);
        assert_eq!(setup_block[6], 0);
        assert_eq!(setup_block[7], 0);
        assert_eq!(setup_block[8], 0);
        assert_eq!(setup_block[9], 0);
    }

    #[tokio::test]
    async fn test_process_x11_setup_replace_cookie() {
        let mut input = vec![0x6cu8, 0, 11, 0, 0, 0];
        input.extend_from_slice(&(18u16.to_le_bytes()));
        input.extend_from_slice(&(16u16.to_le_bytes()));
        input.extend_from_slice(&[0, 0]);

        let proto_name = b"MIT-MAGIC-COOKIE-1";
        input.extend_from_slice(proto_name);
        input.extend_from_slice(&[0, 0]);

        let fake_cookie = [7u8; 16];
        input.extend_from_slice(&fake_cookie);

        let real_cookie = [9u8; 16];
        let cursor = std::io::Cursor::new(input);
        let (_, setup_block) = process_x11_setup(cursor, &fake_cookie, &real_cookie)
            .await
            .unwrap();

        assert_eq!(setup_block[0], 0x6c);
        let name_len = u16::from_le_bytes([setup_block[6], setup_block[7]]);
        assert_eq!(name_len, 18);
        let data_len = u16::from_le_bytes([setup_block[8], setup_block[9]]);
        assert_eq!(data_len, 16);
        assert_eq!(&setup_block[12..30], proto_name);
        assert_eq!(&setup_block[32..48], &real_cookie);
    }

    #[tokio::test]
    async fn test_process_x11_setup_rejects_empty_fake_cookie() {
        let mut input = vec![0x6cu8, 0, 11, 0, 0, 0];
        input.extend_from_slice(&(0u16.to_le_bytes()));
        input.extend_from_slice(&(0u16.to_le_bytes()));
        input.extend_from_slice(&[0, 0]);

        let cursor = std::io::Cursor::new(input.clone());
        let res = process_x11_setup(cursor, &[], &[]).await;
        assert!(
            res.is_err(),
            "empty fake_cookie must be rejected rather than skipping validation"
        );

        let cursor2 = std::io::Cursor::new(input);
        let res2 = process_x11_setup(cursor2, &[], &[9u8; 16]).await;
        assert!(
            res2.is_err(),
            "empty fake_cookie must never inject real_cookie into an unauthenticated connection"
        );
    }

    #[test]
    fn test_is_safe_client_env_var_blocks_dangerous_linker_and_control_vars() {
        assert!(is_safe_client_env_var("COLORTERM=truecolor"));
        assert!(is_safe_client_env_var("LANG=en_US.UTF-8"));
        assert!(!is_safe_client_env_var("LD_PRELOAD=/tmp/evil.so"));
        assert!(!is_safe_client_env_var("ld_preload=/tmp/evil.so"));
        assert!(!is_safe_client_env_var("LD_LIBRARY_PATH=/tmp"));
        assert!(!is_safe_client_env_var(
            "DYLD_INSERT_LIBRARIES=/tmp/evil.dylib"
        ));
        assert!(!is_safe_client_env_var("BASH_ENV=/tmp/rc"));
        assert!(!is_safe_client_env_var("ENV=/tmp/rc"));
        assert!(!is_safe_client_env_var("FOO=bar\nETRCMD:id"));
        assert!(!is_safe_client_env_var("NO_EQUALS"));
        assert!(!is_safe_client_env_var("=EMPTY_KEY"));
    }

    #[tokio::test]
    async fn test_process_x11_setup_mismatch() {
        let mut input = vec![0x6cu8, 0, 11, 0, 0, 0];
        input.extend_from_slice(&(18u16.to_le_bytes()));
        input.extend_from_slice(&(16u16.to_le_bytes()));
        input.extend_from_slice(&[0, 0]);

        let proto_name = b"MIT-MAGIC-COOKIE-1";
        input.extend_from_slice(proto_name);
        input.extend_from_slice(&[0, 0]);

        let fake_cookie = [7u8; 16];
        input.extend_from_slice(&[8u8; 16]);

        let cursor = std::io::Cursor::new(input);
        let res = process_x11_setup(cursor, &fake_cookie, &[]).await;
        assert!(res.is_err());
    }
}
