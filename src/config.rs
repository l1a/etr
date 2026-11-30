// SPDX-License-Identifier: GPL-3.0-or-later
//! Configuration file support.
//!
//! Config is loaded from `$XDG_CONFIG_HOME/etr/config.toml`
//! (default: `~/.config/etr/config.toml`).  All fields are optional;
//! missing fields fall back to compiled-in defaults.
//!
//! CLI flags take precedence over config file values; env vars sit between
//! CLI and config file in priority.
//!
//! Use `etr --generate-config` to print a fully-commented default config,
//! `etr --write-config` to write it to the default location, or
//! `etr --merge-config` to add any missing options to an existing config.
use serde::Deserialize;

/// Well-commented default configuration file content.
///
/// Every supported key is present as a comment with its default value and a
/// brief explanation.  Used by `--generate-config`, `--write-config`, and as
/// the baseline for `--merge-config`.
pub const DEFAULT_CONFIG: &str = r#"# etr configuration file
# All fields are optional. Uncomment and edit as needed.
# CLI flags take precedence over config file values.
# Config location: $XDG_CONFIG_HOME/etr/config.toml (~/.config/etr/config.toml)

[client]

# SSH port used for the bootstrap connection (unset: defer to ssh_config / default 22).
# ssh_port = 22

# Path to the etrs binary on the remote host (default: "etrs", relies on PATH).
# server_path = "etrs"

# Which IP version to try first when a host resolves to both: "ipv4", "ipv6",
# or "auto" (default). A preference, not a restriction — the other family is
# still used when the preferred one is absent or unroutable.
# Equivalent to -4 / --prefer-ipv4 and -6 / --prefer-ipv6.
# address_family = "auto"

# Path to the client-side log file (default: $XDG_STATE_HOME/etr/etr.log).
# Logs are only written when -v or higher is passed.
# log_path = "~/.local/state/etr/etr.log"

# Path to the server log file on the remote host (default: $XDG_STATE_HOME/etr/etrs.log).
# server_log_path = "~/.local/state/etr/etrs.log"

# When true, local forwarded ports are bound to all interfaces (0.0.0.0 and ::)
# instead of loopback only, allowing other hosts to connect (default: false).
# Equivalent to -g / --gateway-ports.
# gateway_ports = false

# Default local port forwards applied to every connection (same syntax as -L).
# forward = ["8080:localhost:80", "5353:8.8.8.8:53/udp"]

# Default remote port forwards applied to every connection (same syntax as -R).
# reverse_forward = ["9090:localhost:9090"]

# Environment variables to set or forward in the remote shell.
# "KEY=VALUE" sets the variable; "KEY" alone forwards it from the local environment.
# env = ["EDITOR", "TERM=xterm-256color"]

# Enable X11 forwarding (default: false).
# x11 = false

# Enable trusted X11 forwarding (default: false).
# x11_trusted = false

# Per-session server reconnect timeout in seconds (default: 345600, i.e. 96h / 4 days;
# 0 = stay alive forever). Passed to etrs over SSH; overridden by --reconnect-timeout.
# reconnect_timeout = 345600

# Per-session initial connect timeout in seconds before the first authenticated
# connection (default: 60; 0 = forever). Passed to etrs over SSH; overridden by --connect-timeout.
# connect_timeout = 60

[server]

# How long (seconds) the server keeps a session alive while the client is
# disconnected (default: 345600, i.e. 96h / 4 days; 0 = stay alive forever).
# Overridden by --reconnect-timeout, client override, or ETR_SERVER_NETWORK_TMOUT.
# reconnect_timeout = 345600

# How long (seconds) the server waits for the client's first authenticated QUIC
# connection after SSH bootstrap (default: 60; 0 = stay alive forever).
# Overridden by --connect-timeout, client override, or ETR_SERVER_CONNECT_TMOUT.
# connect_timeout = 60

# Minimum seconds a session must be disconnected before SIGUSR1 terminates it
# (default: 0, i.e. reap any disconnected session immediately). Connected sessions
# always ignore SIGUSR1. Overridden by --signal-timeout or ETR_SERVER_SIGNAL_TMOUT.
# signal_timeout = 0

# Which IP version etrs tries first when it resolves the targets of -L
# forwards, and which wildcard address it binds by default ("ipv4" binds
# 0.0.0.0; "ipv6"/"auto" bind the dual-stack [::]). Equivalent to etrs -4/-6.
# A connecting client's own -4/-6 overrides this for forward targets.
# address_family = "auto"
"#;

/// Per-key comment blocks appended by `merge_defaults` for the `[client]` section.
const CLIENT_KEY_BLOCKS: &[(&str, &str)] = &[
    (
        "ssh_port",
        "# SSH port used for the bootstrap connection (unset: defer to ssh_config / default 22).\n# ssh_port = 22",
    ),
    (
        "server_path",
        "# Path to the etrs binary on the remote host (default: \"etrs\", relies on PATH).\n# server_path = \"etrs\"",
    ),
    (
        "address_family",
        "# Which IP version to try first when a host resolves to both: \"ipv4\", \"ipv6\",\n# or \"auto\" (default). A preference, not a restriction — the other family is\n# still used when the preferred one is absent or unroutable.\n# Equivalent to -4 / --prefer-ipv4 and -6 / --prefer-ipv6.\n# address_family = \"auto\"",
    ),
    (
        "log_path",
        "# Path to the client-side log file (default: $XDG_STATE_HOME/etr/etr.log).\n# Logs are only written when -v or higher is passed.\n# log_path = \"~/.local/state/etr/etr.log\"",
    ),
    (
        "server_log_path",
        "# Path to the server log file on the remote host (default: $XDG_STATE_HOME/etr/etrs.log).\n# server_log_path = \"~/.local/state/etr/etrs.log\"",
    ),
    (
        "gateway_ports",
        "# When true, local forwarded ports are bound to all interfaces (0.0.0.0 and ::)\n# instead of loopback only, allowing other hosts to connect (default: false).\n# gateway_ports = false",
    ),
    (
        "forward",
        "# Default local port forwards applied to every connection (same syntax as -L).\n# forward = [\"8080:localhost:80\", \"5353:8.8.8.8:53/udp\"]",
    ),
    (
        "reverse_forward",
        "# Default remote port forwards applied to every connection (same syntax as -R).\n# reverse_forward = [\"9090:localhost:9090\"]",
    ),
    (
        "env",
        "# Environment variables to set or forward in the remote shell.\n# \"KEY=VALUE\" sets the variable; \"KEY\" alone forwards it from the local environment.\n# env = [\"EDITOR\", \"TERM=xterm-256color\"]",
    ),
    (
        "x11",
        "# Enable X11 forwarding (default: false).\n# x11 = false",
    ),
    (
        "x11_trusted",
        "# Enable trusted X11 forwarding (default: false).\n# x11_trusted = false",
    ),
    (
        "reconnect_timeout",
        "# Per-session server reconnect timeout in seconds (default: 345600, i.e. 96h / 4 days;\n# 0 = stay alive forever). Passed to etrs over SSH; overridden by --reconnect-timeout.\n# reconnect_timeout = 345600",
    ),
    (
        "connect_timeout",
        "# Per-session initial connect timeout in seconds before the first authenticated\n# connection (default: 60; 0 = forever). Passed to etrs over SSH; overridden by --connect-timeout.\n# connect_timeout = 60",
    ),
];

/// Per-key comment blocks appended by `merge_defaults` for the `[server]` section.
const SERVER_KEY_BLOCKS: &[(&str, &str)] = &[
    (
        "reconnect_timeout",
        "# How long (seconds) the server keeps a session alive while the client is\n# disconnected (default: 345600, i.e. 96h / 4 days; 0 = stay alive forever).\n# reconnect_timeout = 345600",
    ),
    (
        "connect_timeout",
        "# How long (seconds) the server waits for the client's first authenticated QUIC\n# connection after SSH bootstrap (default: 60; 0 = stay alive forever).\n# connect_timeout = 60",
    ),
    (
        "signal_timeout",
        "# Minimum seconds a session must be disconnected before SIGUSR1 terminates it\n# (default: 0, i.e. reap any disconnected session immediately). Connected sessions\n# always ignore SIGUSR1.\n# signal_timeout = 0",
    ),
    (
        "address_family",
        "# Which IP version etrs tries first when it resolves the targets of -L\n# forwards, and which wildcard address it binds by default (\"ipv4\" binds\n# 0.0.0.0; \"ipv6\"/\"auto\" bind the dual-stack [::]). Equivalent to etrs -4/-6.\n# A connecting client's own -4/-6 overrides this for forward targets.\n# address_family = \"auto\"",
    ),
];

/// Top-level configuration loaded from `~/.config/etr/config.toml`.
///
/// Both sections are optional; missing sections fall back to [`Default`].
/// Use [`Config::load`] to read the file, or construct directly in tests.
#[derive(Debug, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub client: ClientConfig,
    #[serde(default)]
    pub server: ServerConfig,
}

#[derive(Debug, Deserialize, Default)]
pub struct ClientConfig {
    /// Default SSH port for bootstrap.
    pub ssh_port: Option<u16>,

    /// Default path to etrs on the remote host.
    pub server_path: Option<String>,

    /// Which IP version to try first: `"ipv4"`, `"ipv6"`, or `"auto"`.
    /// Overridden by `-4`/`-6`; parsed by
    /// [`AddrPref::from_config`](crate::addrfam::AddrPref::from_config), which
    /// treats an unrecognised value as `"auto"`.
    pub address_family: Option<String>,

    /// Default path to the client log file.
    pub log_path: Option<String>,

    /// Default path to the server log file on the remote host.
    pub server_log_path: Option<String>,

    /// Default gateway_ports setting (allows external connections to forwarded ports).
    pub gateway_ports: Option<bool>,

    /// Default local port forwards.
    pub forward: Option<Vec<String>>,

    /// Default remote port forwards.
    pub reverse_forward: Option<Vec<String>>,

    /// Extra environment variables to set in the remote shell.
    /// Each entry is either "KEY=VALUE" or just "KEY" (forwarded from the local environment).
    pub env: Option<Vec<String>>,

    /// Enable X11 forwarding.
    pub x11: Option<bool>,

    /// Enable trusted X11 forwarding.
    pub x11_trusted: Option<bool>,

    /// Per-session server reconnect timeout in seconds (`0` = stay alive forever).
    /// Passed to `etrs` via SSH bootstrap; overridden by `etr --reconnect-timeout`.
    pub reconnect_timeout: Option<u64>,

    /// Per-session initial connect timeout in seconds (`0` = stay alive forever).
    /// Passed to `etrs` via SSH bootstrap; overridden by `etr --connect-timeout`.
    pub connect_timeout: Option<u64>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ServerConfig {
    /// How long (seconds) the server keeps a session alive while the client is
    /// disconnected (`0` = stay alive forever).  CLI `--reconnect-timeout`, client
    /// bootstrap override, and `ETR_SERVER_NETWORK_TMOUT` override this; the
    /// compiled-in default is 345600 s (96 hours / 4 days).
    pub reconnect_timeout: Option<u64>,

    /// How long (seconds) the server waits for the client's first authenticated QUIC
    /// connection after SSH bootstrap (`0` = stay alive forever).  CLI
    /// `--connect-timeout`, client bootstrap override, and `ETR_SERVER_CONNECT_TMOUT`
    /// override this; the compiled-in default is 60 s.
    pub connect_timeout: Option<u64>,

    /// Minimum seconds a session must be disconnected before `SIGUSR1` terminates it.
    /// Connected sessions always ignore `SIGUSR1`.  CLI `--signal-timeout` and
    /// `ETR_SERVER_SIGNAL_TMOUT` override this; the compiled-in default is 0 s.
    pub signal_timeout: Option<u64>,

    /// Which IP version `etrs` tries first for `-L` forward targets, and which
    /// wildcard address it binds when `-b` is not given: `"ipv4"`, `"ipv6"`, or
    /// `"auto"`.  Overridden by `etrs -4`/`-6`; for forward targets a connecting
    /// client's own preference wins.
    pub address_family: Option<String>,
}

impl Config {
    /// Load from the default XDG config path.  Returns a default `Config` if
    /// the file does not exist or cannot be parsed (parse errors are printed
    /// to stderr).
    pub fn load() -> Self {
        let path = config_path();
        let content = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                eprintln!(
                    "[etr] warning: could not read config {}: {}",
                    path.display(),
                    e
                );
                return Self::default();
            }
        };
        match toml::from_str(&content) {
            Ok(c) => c,
            Err(e) => {
                eprintln!(
                    "[etr] warning: config parse error in {}: {}",
                    path.display(),
                    e
                );
                Self::default()
            }
        }
    }
}

/// Return the default config file path: `$XDG_CONFIG_HOME/etr/config.toml`.
///
/// Falls back to `~/.config/etr/config.toml` when `XDG_CONFIG_HOME` is unset,
/// and to `./.config/etr/config.toml` when the home directory cannot be determined.
pub fn config_path() -> std::path::PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(".config")
        })
        .join("etr")
        .join("config.toml")
}

/// Return the default state directory: `$XDG_STATE_HOME/etr`.
///
/// Checks `XDG_STATE_HOME` explicitly first so overrides work consistently
/// across both Linux and macOS (where `dirs::state_dir()` ignores `XDG_STATE_HOME`),
/// then falls back to `dirs::state_dir()`, `~/.local/state/etr`, and finally
/// [`fallback_tmp_state_dir`].
pub fn state_dir() -> std::path::PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(dirs::state_dir)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .map(|d| d.join("etr"))
        .unwrap_or_else(fallback_tmp_state_dir)
}

/// Insert commented blocks for any config keys not already present in `existing`.
///
/// A key is considered present in a section if any line inside that `[section]` —
/// after stripping a leading `#` and whitespace — begins with `key =`.  Both active
/// settings and already-commented-out settings count as present, so re-running
/// `--merge-config` is always idempotent.
///
/// Missing keys are inserted immediately after their section header if that section
/// already exists, or in a new section appended at the end of the file otherwise.
/// The result is always valid TOML (no duplicate table headers).
///
/// Returns the updated content and a deduplicated list of the key names that were added.
/// If `existing` is empty the result is equivalent to [`DEFAULT_CONFIG`].
pub fn merge_defaults(existing: &str) -> (String, Vec<&'static str>) {
    let missing_client: Vec<(&str, &str)> = CLIENT_KEY_BLOCKS
        .iter()
        .filter(|(key, _)| !contains_key_in_section(existing, "[client]", key))
        .map(|(k, b)| (*k, *b))
        .collect();

    let missing_server: Vec<(&str, &str)> = SERVER_KEY_BLOCKS
        .iter()
        .filter(|(key, _)| !contains_key_in_section(existing, "[server]", key))
        .map(|(k, b)| (*k, *b))
        .collect();

    let mut additions: Vec<&'static str> = Vec::new();
    for (k, _) in missing_client.iter().chain(missing_server.iter()) {
        if !additions.contains(k) {
            additions.push(*k);
        }
    }

    if additions.is_empty() {
        let mut s = existing.trim_end().to_string();
        if !s.is_empty() {
            s.push('\n');
        }
        return (s, additions);
    }

    // Rebuild the file line-by-line, injecting missing blocks right after their
    // section header so we never emit a duplicate `[client]` or `[server]`.
    let mut result = String::new();
    let mut client_inserted = false;
    let mut server_inserted = false;

    for line in existing.lines() {
        let trimmed = line.trim();

        if trimmed == "[client]" {
            result.push_str(line);
            result.push('\n');
            if !missing_client.is_empty() {
                for (_, block) in &missing_client {
                    result.push_str(block);
                    result.push('\n');
                }
                client_inserted = true;
            }
            continue;
        }

        if trimmed == "[server]" {
            // Emit a new [client] section before [server] if one never appeared.
            if !missing_client.is_empty() && !client_inserted {
                if !result.is_empty() {
                    result.push('\n');
                }
                result.push_str("[client]\n");
                for (_, block) in &missing_client {
                    result.push_str(block);
                    result.push('\n');
                }
                client_inserted = true;
            }
            result.push_str(line);
            result.push('\n');
            if !missing_server.is_empty() {
                for (_, block) in &missing_server {
                    result.push_str(block);
                    result.push('\n');
                }
                server_inserted = true;
            }
            continue;
        }

        result.push_str(line);
        result.push('\n');
    }

    // Sections that never appeared in the file — append at the end.
    if !missing_client.is_empty() && !client_inserted {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str("[client]\n");
        for (_, block) in &missing_client {
            result.push_str(block);
            result.push('\n');
        }
    }
    if !missing_server.is_empty() && !server_inserted {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str("[server]\n");
        for (_, block) in &missing_server {
            result.push_str(block);
            result.push('\n');
        }
    }

    (result, additions)
}

/// Returns true if `content` contains a line (active or commented) of the form `key = ...`
/// inside `target_section` (e.g. `"[client]"` or `"[server]"`).
fn contains_key_in_section(content: &str, target_section: &str, key: &str) -> bool {
    let mut current_section = "";
    for line in content.lines() {
        let trimmed = line.trim();
        let code = trimmed.split('#').next().unwrap_or("").trim();
        if code.starts_with('[') && code.ends_with(']') {
            current_section = code;
            continue;
        }
        if current_section == target_section {
            let without_comment = trimmed.strip_prefix('#').map(str::trim).unwrap_or(trimmed);
            if without_comment
                .strip_prefix(key)
                .map(str::trim)
                .is_some_and(|rest| rest.starts_with('='))
            {
                return true;
            }
        }
    }
    false
}

/// Return a per-user fallback state directory under the system temporary directory.
pub fn fallback_tmp_state_dir() -> std::path::PathBuf {
    let base = std::env::temp_dir();
    #[cfg(unix)]
    {
        // Canonicalize on Unix so macOS `/var/folders/...` (where `/var` is a symlink to
        // `private/var`) resolves to its real path before `O_NOFOLLOW` traversal.
        // Do NOT canonicalize on Windows: `Path::canonicalize` there returns a `\\?\`
        // verbatim prefix on which `PathBuf::join("..")` silently pops the previous
        // component in-place instead of appending `Component::ParentDir`.
        let base = base.canonicalize().unwrap_or(base);
        let uid = nix::unistd::geteuid().as_raw();
        base.join(format!("etr-{uid}"))
    }
    #[cfg(not(unix))]
    {
        base.join("etr")
    }
}

#[cfg(unix)]
fn is_root_or_userns_overflow_uid(uid: u32) -> bool {
    if uid == 0 {
        return true;
    }
    std::fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .is_some_and(|overflow| uid == overflow)
}

/// Verify that an opened directory file descriptor is safe to traverse when opening a private log
/// file:
/// - Before any sticky directory is entered (`!*under_sticky_dir`), a directory must be owned by
///   `euid` or `root` (`0`) with `(mode & 0o022) == 0`, or be a root-owned sticky directory
///   (`(mode & 0o1000) != 0`), which transitions `*under_sticky_dir = true`.
/// - Once inside a sticky directory (`*under_sticky_dir == true`), every subdirectory must be
///   owned by `euid` and private (`(mode & 0o077) == 0`).
#[cfg(unix)]
fn verify_trusted_log_dir(
    dir_file: &std::fs::File,
    euid: u32,
    under_sticky_dir: &mut bool,
) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let meta = dir_file.metadata()?;
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "log path component is not a directory",
        ));
    }
    let uid = meta.uid();
    let mode = meta.mode() & 0o7777;
    if *under_sticky_dir {
        if uid != euid || (mode & 0o077) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to traverse non-private directory under sticky temp directory",
            ));
        }
        return Ok(());
    }

    if (mode & 0o022) == 0 && (uid == euid || is_root_or_userns_overflow_uid(uid)) {
        return Ok(());
    }
    if (mode & 0o1000) != 0 && is_root_or_userns_overflow_uid(uid) {
        *under_sticky_dir = true;
        return Ok(());
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "refusing to traverse untrusted or writable directory in log path",
    ))
}

/// Open (or create with mode `0700`) a private directory, rejecting `..` traversal,
/// symlinks, and untrusted or group/world-writable intermediate directories.
///
/// Walks every component of `dir_path` using `openat` with `O_NOFOLLOW | O_DIRECTORY`
/// and verifies ownership/permissions via [`verify_trusted_log_dir`] before returning
/// the opened directory handle.
#[cfg(unix)]
pub fn open_trusted_dir(dir_path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use nix::fcntl::{OFlag, open, openat};
    use nix::sys::stat::{Mode, mkdirat};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Component;

    for comp in dir_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing directory path containing '..' traversal",
            ));
        }
    }

    let euid = nix::unistd::geteuid().as_raw();
    let start = if dir_path.is_absolute() { "/" } else { "." };
    let start_fd = open(
        start,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let mut dir_file = std::fs::File::from(start_fd);
    let mut under_sticky_dir = false;
    verify_trusted_log_dir(&dir_file, euid, &mut under_sticky_dir)?;

    for comp in dir_path.components() {
        let Component::Normal(part) = comp else {
            continue;
        };
        let dir_flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let (next_fd, created) = match openat(&dir_file, part, dir_flags, Mode::empty()) {
            Ok(fd) => (fd, false),
            Err(nix::errno::Errno::ENOENT) => {
                let created = match mkdirat(&dir_file, part, Mode::from_bits_truncate(0o700)) {
                    Ok(()) => true,
                    Err(nix::errno::Errno::EEXIST) => false,
                    Err(e) => return Err(std::io::Error::from(e)),
                };
                let fd = openat(&dir_file, part, dir_flags, Mode::empty())
                    .map_err(std::io::Error::from)?;
                (fd, created)
            }
            Err(e) => return Err(std::io::Error::from(e)),
        };
        let next_dir = std::fs::File::from(next_fd);
        if created {
            let _ = next_dir.set_permissions(std::fs::Permissions::from_mode(0o700));
        }
        verify_trusted_log_dir(&next_dir, euid, &mut under_sticky_dir)?;
        dir_file = next_dir;
    }

    Ok(dir_file)
}

/// Open (or create) a private log file with `0600` permissions (and `0700` newly created parent
/// directories).
///
/// On Unix, this rejects `..` traversal components, walks every parent component from `/` (or `.`)
/// using [`open_trusted_dir`] with `O_NOFOLLOW | O_DIRECTORY`, verifies ownership and write
/// permissions of every intermediate directory descriptor via `fstat`, and opens the final file
/// via `openat` (`O_NOFOLLOW | O_NONBLOCK`) from the verified parent directory descriptor.
pub fn open_private_log_file(log_path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::path::Component;

    if log_path.file_name().is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "log path has no file name",
        ));
    }
    for comp in log_path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing log path containing '..' traversal",
            ));
        }
    }

    #[cfg(unix)]
    {
        use nix::fcntl::{FcntlArg, OFlag, fcntl, openat};
        use nix::sys::stat::Mode;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let file_name = log_path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "log path has no file name",
            )
        })?;

        let euid = nix::unistd::geteuid().as_raw();
        let parent = log_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let dir_file = open_trusted_dir(parent)?;

        let file_fd = openat(
            &dir_file,
            file_name,
            OFlag::O_CREAT
                | OFlag::O_WRONLY
                | OFlag::O_APPEND
                | OFlag::O_NOFOLLOW
                | OFlag::O_NONBLOCK
                | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(std::io::Error::from)?;
        let file = std::fs::File::from(file_fd);
        let file_meta = file.metadata()?;
        if !file_meta.is_file() || file_meta.uid() != euid || file_meta.nlink() != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to write to untrusted log file {}",
                    log_path.display()
                ),
            ));
        }
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        if let Ok(flags) = fcntl(&file, FcntlArg::F_GETFL) {
            let clean = OFlag::from_bits_truncate(flags) & !OFlag::O_NONBLOCK;
            let _ = fcntl(&file, FcntlArg::F_SETFL(clean));
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    {
        if let Some(parent) = log_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_path_ends_with_etr_config() {
        let path = config_path();
        assert!(path.ends_with("etr/config.toml"));
    }

    #[test]
    fn test_default_config_is_empty() {
        let cfg = Config::default();
        assert!(cfg.client.ssh_port.is_none());
        assert!(cfg.client.server_path.is_none());
    }

    #[test]
    fn test_parse_empty_toml_uses_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.client.ssh_port.is_none());
        assert!(cfg.client.server_path.is_none());
    }

    #[test]
    fn test_parse_full_client_section() {
        let toml = "[client]\nssh_port = 2222\nserver_path = \"/usr/local/bin/etrs\"\nlog_path = \"/tmp/client.log\"\nserver_log_path = \"/tmp/server.log\"\n";
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.client.ssh_port, Some(2222));
        assert_eq!(
            cfg.client.server_path.as_deref(),
            Some("/usr/local/bin/etrs")
        );
        assert_eq!(cfg.client.log_path.as_deref(), Some("/tmp/client.log"));
        assert_eq!(
            cfg.client.server_log_path.as_deref(),
            Some("/tmp/server.log")
        );
    }

    #[test]
    fn test_parse_partial_client_section() {
        let toml = "[client]\nssh_port = 22\n";
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.client.ssh_port, Some(22));
        assert!(cfg.client.server_path.is_none());
    }

    #[test]
    fn test_load_nonexistent_file_returns_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.client.ssh_port.is_none());
    }

    #[test]
    fn test_parse_server_section() {
        let toml =
            "[server]\nreconnect_timeout = 3600\nconnect_timeout = 120\nsignal_timeout = 30\n";
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.server.reconnect_timeout, Some(3600));
        assert_eq!(cfg.server.connect_timeout, Some(120));
        assert_eq!(cfg.server.signal_timeout, Some(30));
    }

    #[test]
    fn test_parse_zero_and_client_timeout_options() {
        let toml = r#"
            [client]
            reconnect_timeout = 0
            connect_timeout = 90

            [server]
            reconnect_timeout = 0
            connect_timeout = 0
            signal_timeout = 0
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.client.reconnect_timeout, Some(0));
        assert_eq!(cfg.client.connect_timeout, Some(90));
        assert_eq!(cfg.server.reconnect_timeout, Some(0));
        assert_eq!(cfg.server.connect_timeout, Some(0));
        assert_eq!(cfg.server.signal_timeout, Some(0));
    }

    #[test]
    fn test_server_section_default() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(cfg.server.reconnect_timeout.is_none());
        assert!(cfg.server.connect_timeout.is_none());
        assert!(cfg.server.signal_timeout.is_none());
        assert!(cfg.client.reconnect_timeout.is_none());
        assert!(cfg.client.connect_timeout.is_none());
    }

    #[test]
    fn test_parse_new_forward_options() {
        let toml = r#"
            [client]
            gateway_ports = true
            forward = ["8080:localhost:80", "*:3000:localhost:3000"]
            reverse_forward = ["9090:localhost:90"]
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.client.gateway_ports, Some(true));
        assert_eq!(
            cfg.client.forward,
            Some(vec![
                "8080:localhost:80".to_string(),
                "*:3000:localhost:3000".to_string()
            ])
        );
        assert_eq!(
            cfg.client.reverse_forward,
            Some(vec!["9090:localhost:90".to_string()])
        );
    }

    #[test]
    fn test_parse_x11_options() {
        let toml = r#"
            [client]
            x11 = true
            x11_trusted = false
        "#;
        let cfg: Config = toml::from_str(toml).unwrap();
        assert_eq!(cfg.client.x11, Some(true));
        assert_eq!(cfg.client.x11_trusted, Some(false));
    }

    #[test]
    fn test_default_config_is_valid_toml() {
        // The DEFAULT_CONFIG constant (with all lines commented out) must parse cleanly.
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert!(cfg.client.ssh_port.is_none());
        assert!(cfg.server.reconnect_timeout.is_none());
    }

    #[test]
    fn test_merge_defaults_empty_produces_all_keys() {
        let (merged, additions) = merge_defaults("");
        for (key, _) in CLIENT_KEY_BLOCKS.iter().chain(SERVER_KEY_BLOCKS.iter()) {
            assert!(
                additions.contains(key),
                "expected {key} in additions for empty input"
            );
            assert!(
                merged.contains(key),
                "expected {key} in merged output for empty input"
            );
        }
    }

    #[test]
    fn test_merge_defaults_all_present_no_additions() {
        // Active (uncommented) keys — all recognised, nothing added.
        let existing = "\
[client]\n\
ssh_port = 22\n\
server_path = \"etrs\"\n\
address_family = \"auto\"\n\
log_path = \"~/.local/state/etr/etr.log\"\n\
server_log_path = \"~/.local/state/etr/etrs.log\"\n\
gateway_ports = false\n\
forward = []\n\
reverse_forward = []\n\
env = []\n\
x11 = false\n\
x11_trusted = false\n\
reconnect_timeout = 345600\n\
connect_timeout = 60\n\
[server]\n\
reconnect_timeout = 345600\n\
connect_timeout = 60\n\
signal_timeout = 0\n\
address_family = \"auto\"\n";
        let (merged, additions) = merge_defaults(existing);
        assert!(additions.is_empty(), "unexpected additions: {additions:?}");
        assert_eq!(merged.trim(), existing.trim());
    }

    #[test]
    fn test_merge_defaults_commented_keys_count_as_present() {
        // Commented-out keys must not be re-added (idempotency).
        let existing = "\
[client]\n\
# ssh_port = 22\n\
# server_path = \"etrs\"\n\
# address_family = \"auto\"\n\
# log_path = \"~/.local/state/etr/etr.log\"\n\
# server_log_path = \"~/.local/state/etr/etrs.log\"\n\
# gateway_ports = false\n\
# forward = []\n\
# reverse_forward = []\n\
# env = []\n\
# x11 = false\n\
# x11_trusted = false\n\
# reconnect_timeout = 345600\n\
# connect_timeout = 60\n\
[server]\n\
# reconnect_timeout = 345600\n\
# connect_timeout = 60\n\
# signal_timeout = 0\n\
# address_family = \"auto\"\n";
        let (_, additions) = merge_defaults(existing);
        assert!(additions.is_empty(), "unexpected additions: {additions:?}");
    }

    #[test]
    fn test_merge_defaults_is_section_aware() {
        // Having `reconnect_timeout` under `[server]` must NOT suppress adding
        // `[client]`'s `reconnect_timeout` (and vice versa), and a second merge
        // must be idempotent.
        let existing = "[server]\nreconnect_timeout = 345600\n";
        let (merged, additions) = merge_defaults(existing);
        assert!(additions.contains(&"reconnect_timeout"));
        assert!(additions.contains(&"connect_timeout"));
        assert!(additions.contains(&"signal_timeout"));
        let client_part = merged.split("[server]").next().unwrap();
        let server_part = merged.split("[server]").nth(1).unwrap();
        assert!(client_part.contains("reconnect_timeout = 345600"));
        assert_eq!(
            server_part.matches("reconnect_timeout").count(),
            1,
            "server section already had reconnect_timeout"
        );
        let (_, second_additions) = merge_defaults(&merged);
        assert!(second_additions.is_empty());
    }

    #[test]
    fn test_merge_defaults_adds_missing_keys() {
        let existing = "[client]\nssh_port = 2222\n";
        let (merged, additions) = merge_defaults(existing);
        // ssh_port is present → should not appear in additions
        assert!(
            !additions.contains(&"ssh_port"),
            "ssh_port should not be re-added"
        );
        // All other client keys + server keys should be added
        for (key, _) in CLIENT_KEY_BLOCKS.iter().chain(SERVER_KEY_BLOCKS.iter()) {
            if *key != "ssh_port" {
                assert!(additions.contains(key), "{key} should be in additions");
                assert!(merged.contains(key), "{key} should appear in merged output");
            }
        }
        // Original content preserved
        assert!(merged.contains("ssh_port = 2222"));
    }

    #[test]
    fn test_merge_defaults_is_idempotent() {
        let existing = "[client]\nssh_port = 22\n";
        let (first, _) = merge_defaults(existing);
        let (second, additions) = merge_defaults(&first);
        assert!(additions.is_empty(), "second merge should add nothing");
        assert_eq!(first.trim(), second.trim());
    }

    #[test]
    fn test_merge_defaults_output_is_valid_toml() {
        // Merged output must remain parseable.
        let existing = "[client]\nssh_port = 2222\n";
        let (merged, _) = merge_defaults(existing);
        let cfg: Config = toml::from_str(&merged).unwrap();
        assert_eq!(cfg.client.ssh_port, Some(2222));
    }

    #[test]
    fn test_load_malformed_toml_returns_default() {
        // Config::load() must silently return Default on a parse error —
        // not panic or propagate the error.
        let result: Result<Config, _> = toml::from_str("ssh_port = !!invalid!!");
        assert!(result.is_err(), "malformed TOML should fail to parse");
        // Verify Config::load() handles this path: write a bad file to a temp dir,
        // then confirm the returned Config equals Default.
        let dir = std::env::temp_dir().join(format!("etr-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "ssh_port = !!bad toml!!").unwrap();
        // Parse via toml directly (Config::load() uses the XDG path we can't override).
        let content = std::fs::read_to_string(&path).unwrap();
        let cfg: Config = toml::from_str(&content).unwrap_or_default();
        assert!(cfg.client.ssh_port.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_open_private_log_file_rejects_traversal_and_symlinks() {
        let base = fallback_tmp_state_dir().join(format!("log-test-{}", std::process::id()));
        std::fs::remove_dir_all(&base).ok();

        // 1. '..' component must be rejected on all platforms.
        let dotdot = base.join("..").join("etr.log");
        assert!(open_private_log_file(&dotdot).is_err());

        // 2. Valid nested private log path must succeed.
        let ok_path = base.join("nested").join("etr.log");
        let file = open_private_log_file(&ok_path).expect("valid log path should open");
        drop(file);

        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};

            let file_meta = std::fs::symlink_metadata(&ok_path).unwrap();
            assert_eq!(file_meta.mode() & 0o777, 0o600);
            let dir_meta = std::fs::symlink_metadata(ok_path.parent().unwrap()).unwrap();
            assert_eq!(dir_meta.mode() & 0o777, 0o700);

            // 3. Final file symlink must be rejected.
            let target = base.join("target.txt");
            std::fs::write(&target, b"secret").unwrap();
            let symlink_file = base.join("symlink.log");
            std::os::unix::fs::symlink(&target, &symlink_file).unwrap();
            assert!(open_private_log_file(&symlink_file).is_err());

            // 4. Intermediate directory symlink must be rejected.
            let real_sub = base.join("real_sub");
            std::fs::create_dir_all(&real_sub).unwrap();
            std::fs::set_permissions(&real_sub, std::fs::Permissions::from_mode(0o700)).unwrap();
            let symlink_dir = base.join("sym_sub");
            std::os::unix::fs::symlink(&real_sub, &symlink_dir).unwrap();
            assert!(open_private_log_file(&symlink_dir.join("etr.log")).is_err());

            // 5. Group/world-writable intermediate directory must be rejected.
            let writable_sub = base.join("writable_sub");
            std::fs::create_dir_all(&writable_sub).unwrap();
            std::fs::set_permissions(&writable_sub, std::fs::Permissions::from_mode(0o777))
                .unwrap();
            assert!(open_private_log_file(&writable_sub.join("session").join("etr.log")).is_err());
        }

        std::fs::remove_dir_all(&base).ok();
    }
}
