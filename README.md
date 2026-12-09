# etr

<img src="assets/logos/etr-logo-256.png" alt="etr logo" width="128" height="128">

A Rust reimplementation of [Eternal Terminal](https://eternalterminal.dev/) (`et`) — a remote shell that automatically reconnects without interrupting your session.

Unlike SSH, when your network drops, `etr` keeps the remote shell alive and transparently reconnects when connectivity returns. Like mosh, no server daemon needs to be pre-installed or running: `etr` bootstraps a per-session server process via SSH, then hands off to a persistent [QUIC](https://www.rfc-editor.org/rfc/rfc9000) connection.

## Vibe coded

This project is entirely vibe coded — every line was written by AI (Claude and Gemini) with a human directing at a high level. The code compiles, the tests pass, and the tool works.

The networking and systems design is the part that has had experienced human direction. **What the project has not had is review by working programmers or by cryptographers** — and those are exactly the two kinds of scrutiny it would benefit from most:

- **Modern Rust programmers.** Idiomatic style, API design, async/concurrency correctness, error handling — the things a practising engineer spots immediately and an AI happily reproduces from a plausible pattern.
- **Encryption and protocol-security experts.** etr deliberately uses standard TLS 1.3 via QUIC (`X25519MLKEM768` hybrid post-quantum key exchange via `aws-lc-rs`, with classical ECDHE fallback) rather than bespoke crypto, but the surrounding design still deserves expert eyes: the SSH-bootstrapped certificate pinning, the session passkey handling, replay and reconnect semantics, and whether ephemeral TLS certificate signatures (`ECDSA P-384`) or CNSA 2.0 options (`ML-KEM-1024`) warrant bootstrap negotiation.

If you spot something wrong, fragile, or just un-idiomatic, please open an issue or a PR — your expertise is exactly what this project needs. See [CONTRIBUTING.md](CONTRIBUTING.md) for how to get started, [PROTOCOL.md](PROTOCOL.md) for the wire format, and [SECURITY.md](SECURITY.md) for reporting anything sensitive privately.

## Quick start

```bash
# Install
cargo install etr

# Connect
etr user@host

# Run a remote command (exits when the command exits)
etr user@host btop
etr user@host 'distrobox -- btop'

# Connect on a non-standard SSH port
etr -s 2222 user@host

# Port forward (survives network interruptions)
etr -L 5432:db-host:5432 user@jumphost
```

The only requirement on the server is that `etrs` is in PATH (installed alongside `etr` by `cargo install`).

## How it works

1. `etr` SSHes to the server and starts `etrs`, which generates an ephemeral self-signed TLS certificate, binds a random QUIC port, writes `PORT <n> CERT <fingerprint>` to stdout, and forks into the background. The SSH connection then closes.
2. `etr` connects to that QUIC port with the pinned certificate (analogous to SSH host-key pinning — no CA needed). A `SessionOpen` message authenticates with the passkey that was shared over SSH.
3. All terminal I/O and port-forward traffic flows over QUIC streams. If the connection drops, `etr` reconnects automatically and the server replays any unacknowledged data — the remote shell keeps running throughout.

## Install

```bash
cargo install etr
```

Both `etr` (client) and `etrs` (server) are installed. The server must be reachable in PATH on the remote host (true automatically when both machines use `cargo install`).

### Arch Linux (AUR)

Prebuilt binaries are packaged as [`etr-terminal-bin`](https://aur.archlinux.org/packages/etr-terminal-bin) (x86_64 and aarch64):

```bash
paru -S etr-terminal-bin   # or: yay -S etr-terminal-bin
```

Installs both binaries, both man pages and bash/zsh/fish/nushell completions.

(The AUR packages named `etr`/`etr-bin` are an unrelated traceroute tool.)

### Fedora (COPR)

```bash
sudo dnf copr enable kentobias/etr
sudo dnf install etr
```

Builds are provided for Fedora 44 and 45 on `x86_64` and `aarch64`, installing both binaries, both man pages, bash/zsh/fish/nushell completions, hicolor icons and an example desktop file.

### macOS and Linux (Homebrew)

```bash
brew install l1a/etr/etr
```

Builds from source, so it needs the Rust toolchain — Homebrew installs that automatically as a build dependency. Both `etr` and `etrs` are installed.

### Windows (Scoop)

```powershell
scoop bucket add l1a https://github.com/l1a/scoop-etr
scoop install l1a/etr
```

Installs the prebuilt Windows `etr.exe` client binary (for x86_64 or ARM64).

### Prebuilt Linux packages (.rpm / .deb)

Every [GitHub Release](https://github.com/l1a/etr/releases) includes prebuilt `.rpm` (`x86_64`, `aarch64`, built on AlmaLinux 9 / glibc 2.34+) and `.deb` (`amd64`, `arm64`, built on Ubuntu 22.04 / glibc 2.35+) packages, accompanied by `SHA256SUMS`:

```bash
# Debian / Ubuntu
sudo apt install ./etr_<version>-1_amd64.deb

# Fedora / RHEL / AlmaLinux / Rocky
sudo dnf install ./etr-<version>-1.x86_64.rpm
```

Both install `etr`, `etrs`, both man pages, shell completions (bash, zsh, fish, nushell), hicolor icons, documentation (`README.md`, license/copyright), and an example launcher template at `/usr/share/doc/etr/examples/etr.desktop` (with `openssh-client`/`openssh-clients` and `libutempter` runtime dependencies declared).

### Which one to use

| You want | Use |
|---|---|
| The latest release on any platform with Rust | `cargo install etr` |
| A prebuilt package on Debian / Ubuntu | `.deb` from GitHub Releases |
| A prebuilt package on RHEL / AlmaLinux / Rocky / Fedora | `.rpm` from GitHub Releases (or COPR on Fedora) |
| A prebuilt binary on Arch | the AUR package |
| macOS, or Linuxbrew | Homebrew |
| A prebuilt `etr.exe` client on Windows | Scoop |

**Install it on both ends.** `etr` starts `etrs` on the remote host over SSH, so the server needs `etrs` on its `PATH` too — or point at it explicitly with `etr --server-path /path/to/etrs`.

## Build from source

```bash
git clone https://github.com/l1a/etr
cd etr
cargo build --release
# binaries at target/release/etr and target/release/etrs

# Run tests
just test             # runs unit/integration tests
just e2e-local        # runs end-to-end tests (requires tmux and local ssh)

# Run benchmarks
just bench            # runs performance benchmarks via Criterion
```

## Usage

```
etr [OPTIONS] [TARGET] [COMMAND]...

Arguments:
  [TARGET]      Remote host (e.g. user@host or host)
  [COMMAND]...  Optional command to run instead of an interactive shell

Options:
  -s, --ssh-port <PORT>          SSH port (overrides ssh_config Port)
  -4, --prefer-ipv4              Prefer IPv4 (falls back to IPv6)
  -6, --prefer-ipv6              Prefer IPv6 (falls back to IPv4)
  -L <[local_port:]host:port[/udp]>
                                 Forward a local port to a remote address (repeatable)
  -R <[remote_port:]host:port[/udp]>
                                 Forward a remote port to a local address (repeatable)
  -X                             Enable untrusted X11 forwarding
  -Y                             Enable trusted X11 forwarding
  -v, -vv, -vvv                  Verbosity: connection events / QUIC details / stream trace
      --env <KEY[=VALUE]>        Set or forward environment variables to the remote shell (repeatable)
      --reconnect-timeout <SECS> Server reconnect timeout in seconds (0 = forever; default: 345600 / 96h)
      --connect-timeout <SECS>   Server initial connect timeout in seconds (0 = forever; default: 60)
      --server-path <PATH>       Path to etrs on the remote host [default: etrs]
      --log-path <PATH>          Path to the client log file [default: $XDG_STATE_HOME/etr/etr.log]
      --server-log-path <PATH>   Path to the server log file on the remote host [default: $XDG_STATE_HOME/etr/etrs.log]
      --completions <SHELL>      Print shell completions [bash, zsh, fish, nushell, ...]
```

Verbose logs go to `~/.local/state/etr/etr.log` by default during a live session (to avoid corrupting the terminal display), or to the path specified via `--log-path` / config `log_path`. Watch with `tail -f ~/.local/state/etr/etr.log`.

## Transport and security

`etr` uses **QUIC** (via [quinn](https://crates.io/crates/quinn)) which provides:

- **TLS 1.3 with hybrid post-quantum key exchange** — all data is encrypted with `X25519MLKEM768` preferred (automatic classical fallback for older peers); the server's ephemeral certificate is pinned via SSH (no CA, no PKI)
- **Reliable ordered delivery** — no dropped or reordered packets reach the application
- **Multiplexed streams** — PTY and each port-forward run on independent QUIC streams; a slow forward cannot stall the terminal
- **Congestion control** — built-in; no hand-rolled flow control needed

## IPv4 / IPv6

Both binaries are dual-stack: `etrs` binds `[::]` by default, which also serves IPv4
clients, and `etr` connects over whichever family the resolver returns first.

`-4`/`--prefer-ipv4` and `-6`/`--prefer-ipv6` change which family is tried first — for the
SSH bootstrap, the QUIC session, and forward targets on both sides:

```bash
etr -6 user@example.com                       # prefer IPv6 for this session
etr -4 -L 5432:db.internal:5432 user@jumphost # …and for the forward's target on the server
```

Unlike `ssh -4`/`-6`, these are a **preference, not a restriction**: if the host has no
address of the requested family, or none the kernel can route to, `etr` uses the other
family and says so at `-v` rather than failing. Config equivalent: `address_family` under
`[client]` (and `[server]` for a manually started `etrs`).

## Reconnect behaviour

- Transport uses a **30-second** QUIC idle timeout with application heartbeats every **5 seconds** and QUIC keep-alives every **10 seconds**.
- Server waits up to **60 seconds** after SSH bootstrap for the client's first authenticated connection (`--connect-timeout`, `0` = forever).
- Server keeps session state (PTY, stream history) alive for **96 hours (4 days)** by default while disconnected (`--reconnect-timeout`, `0` = stay alive forever).
- On reconnect the client sends its last-received sequence numbers; the server replays any unacknowledged data.
- A new source IP/port is fine — the session is keyed by session ID and passkey, not address.
- Inspect or safely clean up orphaned disconnected sessions on the remote host with `etrs --list`, `etrs --clean` (supports `--older-than <SECS>`), or `pkill -USR1 -x etrs` — connected sessions ignore `SIGUSR1`.

## Port forwarding

Local forwarding (`-L`) connects a local port to a remote host:
```bash
# Forward local port 5432 to db-host:5432 via jumphost (TCP, default)
etr -L 5432:db-host:5432 user@jumphost

# UDP forwarding
etr -L 5353:8.8.8.8:53/udp user@jumphost

# Explicit bind address (e.g. wildcard * or specific IP)
etr -L *:8080:localhost:80 user@host
```

Reverse forwarding (`-R`) connects a remote port on the server to a local host:
```bash
# Forward remote port 8080 to local localhost:80 (TCP, default)
etr -R 8080:localhost:80 user@host

# UDP reverse forwarding
etr -R 5353:127.0.0.1:53/udp user@host

# Reverse forwarding with explicit bind address
etr -R 0.0.0.0:8080:localhost:80 user@host
```

By default, listeners bind to loopback addresses (`127.0.0.1` and `[::1]`). You can use the `-g`/`--gateway-ports` flag to automatically bind all local forwarded ports to wildcard interfaces (`0.0.0.0` and `[::]`), or specify an explicit bind address as the first component of the forward specification.

Multiple `-L` and `-R` specifications can be mixed in a single session.

Port forwards survive the same reconnect cycle as the PTY session. Each TCP connection gets its own QUIC stream; UDP uses a dedicated QUIC stream per forward spec. Multiple concurrent UDP senders on the same forwarded port are supported — each source address gets its own ephemeral socket on the forwarding side, so replies are routed correctly regardless of interleaving. When TCP `-L` or `-R` forwards are active, they automatically use a dedicated secondary QUIC connection on the same server UDP port (negotiated transparently, with automatic single-connection fallback for older peers) so bulk TCP transfers cannot starve interactive PTY output or UDP forwarding.

## Shell completions

Both `etr` and `etrs` support `--completions <shell>` (bash, zsh, fish, elvish, power-shell, nushell).

```bash
# zsh
etr --completions zsh > ~/.zfunc/_etr
etrs --completions zsh > ~/.zfunc/_etrs

# bash
etr --completions bash > /etc/bash_completion.d/etr
etrs --completions bash > /etc/bash_completion.d/etrs

# fish
etr --completions fish > ~/.config/fish/completions/etr.fish
etrs --completions fish > ~/.config/fish/completions/etrs.fish

# nushell
etr --completions nushell | save completions-etr.nu
etrs --completions nushell | save completions-etrs.nu
```

## Desktop entry (Linux)

The `.rpm` and `.deb` packages install the hicolor icons under `/usr/share/icons/hicolor/` and place the template launcher at `/usr/share/doc/etr/examples/etr.desktop` (so no unconfigured launcher appears in your app menu by default). Copy and customize it with your target host:

```bash
cp /usr/share/doc/etr/examples/etr.desktop ~/.local/share/applications/etr.desktop
# then edit ~/.local/share/applications/etr.desktop: Exec=etr user@host
```

Each Linux release also attaches `etr.desktop` and `etr-icon-256.png` directly for manual installs:

```bash
mkdir -p ~/.local/share/icons/hicolor/256x256/apps
cp etr-icon-256.png ~/.local/share/icons/hicolor/256x256/apps/etr.png
cp etr.desktop ~/.local/share/applications/etr.desktop
# then edit ~/.local/share/applications/etr.desktop: Exec=etr user@host
gtk-update-icon-cache ~/.local/share/icons/hicolor 2>/dev/null || true
```

## Configuration

Optional TOML config at `~/.config/etr/config.toml`:

```toml
[client]
ssh_port = 22                        # override SSH port (unset: defer to ssh_config)
server_path = "/usr/local/bin/etrs"  # path to etrs on remote hosts
address_family = "auto"              # "ipv4" / "ipv6" / "auto" — same as -4 / -6
log_path = "/tmp/client.log"         # path to the client log file
server_log_path = "/tmp/server.log"  # path to the server log file on remote host
env = ["COLORTERM", "EDITOR=nvim"]   # variables to set/forward in the remote shell
x11 = false                          # enable X11 forwarding
x11_trusted = false                  # enable trusted X11 forwarding
reconnect_timeout = 345600           # per-session server reconnect timeout in seconds (0 = forever)
connect_timeout = 60                 # per-session server initial connect timeout in seconds (0 = forever)

[server]
reconnect_timeout = 345600           # server default reconnect timeout in seconds (0 = forever)
connect_timeout = 60                 # server initial connect timeout in seconds (0 = forever)
signal_timeout = 0                   # min disconnected seconds before SIGUSR1 kills the session
```

## Limitations

- The `etrs` server runs on Linux and macOS only (it daemonizes itself via `fork`/`setsid`)
- The `etr` client also builds and runs on Windows (interactive sessions and `-L`/`-R` port
  forwarding work; X11 forwarding (`-X`/`-Y`) is not supported on Windows). Run the client
  from a native console (PowerShell/Windows Terminal) — terminals that don't provide a real
  Win32 console (e.g. Git Bash/mintty) won't render raw-mode output correctly.
- Prebuilt binaries published on each release: `etr`+`etrs` for Linux (`x86_64`, `aarch64`)
  and macOS (`aarch64`); `etr` client only for Windows (`x86_64`, `aarch64`)
- Sessions are not persistent across client reboots — the session ID and passkey are in-memory only

## License

GPL-3.0-only
