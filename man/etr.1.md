# NAME

etr - Eternal Terminal client

# SYNOPSIS

**etr** \[*OPTIONS*\] \[*user*@\]*host* \[*command* \[*args*...\]\]

**etr** **\-\-completions** *SHELL*

# DESCRIPTION

**etr** connects to a remote host and starts a persistent terminal session
that survives network interruptions. Unlike SSH, the session keeps running
on the server when the connection drops, and **etr** reconnects transparently
when the network comes back.

**etr** requires no pre-running daemon on the server. It bootstraps the
session by SSHing to the remote host, starting **etrs**(1) on the fly, and
then connecting to it over QUIC (TLS 1.3). Certificate pinning is used in
place of a CA: the server certificate is transmitted over the authenticated
SSH channel and pinned for subsequent QUIC connections.

# OPTIONS

*\[user@\]host*
:   Remote host to connect to. May include an optional *user* prefix
    (e.g. **alice@example.com**). If omitted, help is printed.

*command* \[*args*...\]
:   Optional remote command to execute instead of an interactive shell.
    All words after *host* are joined with spaces and passed to **sh -c**
    on the remote host, so shell metacharacters work as expected.
    The command runs under a PTY, so full-screen programs like **btop**,
    **vim**, and **distrobox** work correctly.
    When the command exits the session ends.

    Examples:

        etr host 'distrobox -- btop'
        etr host ls -la /tmp
        etr host 'tail -f /var/log/syslog | grep error'

**-s**, **\-\-ssh-port** *PORT*
:   SSH port to use for the initial bootstrap connection. Overrides
    **ssh_port** in the config file and **Port** in **ssh_config**(5).
    When unset in both CLI and config, **etr** omits **-p** so **ssh**(1)
    honours **ssh_config**(5) (defaulting to 22).

**-4**, **\-\-prefer-ipv4**
:   Prefer IPv4 when the host resolves to both families.

**-6**, **\-\-prefer-ipv6**
:   Prefer IPv6 when the host resolves to both families.

    These are a **preference, not a restriction** — unlike **ssh**(1)'s
    **-4**/**-6**. The requested family is tried first for the SSH bootstrap,
    the QUIC session, and the targets of **-R** forwards; the other family is
    still used when the host has no address of the preferred one, or has one
    the kernel cannot route to. **etr** therefore never fails purely because
    the requested family was unavailable, and the fallback is reported at
    **-v**.

    The preference is also sent to **etrs**(1), which applies it when
    resolving the targets of **-L** forwards on its own side.

    The two flags are mutually exclusive. Config file equivalent:
    **address_family** under **\[client\]**.

**-v**
:   Increase verbosity. May be repeated up to three times:

    **-v** — connection lifecycle events

    **-vv** — QUIC details (negotiated TLS key exchange/cipher suite) and session ID

    **-vvv** — per-stream trace plus offered and negotiated SSH bootstrap and QUIC TLS algorithms

    When running interactively, verbose output is written to
    **\$XDG_STATE_HOME/etr/etr.log** (default: **~/.local/state/etr/etr.log**)
    to avoid corrupting the raw-mode terminal display. Before the session
    enters raw mode, output goes to stderr.

**-L** \[*bind_address*:\]*local_port*:*remote_host*:*remote_port*\[/*tcp*|/*udp*\]
:   Forward a local port to a remote destination, similar to **ssh -L**.
    The protocol defaults to TCP if not specified. By default, the local listener
    binds to both **127.0.0.1** and **[::1]** loopback interfaces.

    If *bind_address* is specified as **\***, **0.0.0.0**, or **::**, the listener binds
    a single dual-stack **[::]** socket, which accepts both IPv4 and IPv6 connections.
    Alternatively, it can bind to a specific interface IP.
    The **-g** / **\-\-gateway-ports** flag can also be used to bind all forwards to all interfaces.

    This option may be repeated to open multiple forwards concurrently alongside the PTY
    session.

    Examples:

        -L 8080:localhost:80
        -L *:3000:localhost:3000
        -L [::1]:8080:localhost:80
        -L 5353:8.8.8.8:53/udp
        -L 5432:db.internal:5432/tcp

**-R** \[*bind_address*:\]*remote_port*:*local_host*:*local_port*\[/*tcp*|/*udp*\]
:   Forward a remote port on the server to a local destination, similar to **ssh -R**.
    The protocol defaults to TCP if not specified. By default, the remote listener
    on the server binds to both **127.0.0.1** and **[::1]** loopback interfaces.

    If *bind_address* is specified as **\***, **0.0.0.0**, or **::**, the remote listener binds
    a single dual-stack **[::]** socket on the server. Alternatively, it can bind to a specific
    interface IP.  The **-g** / **\-\-gateway-ports** flag also causes remote listeners to bind
    to all interfaces on the server.

    This option may be repeated to open multiple reverse forwards concurrently alongside the PTY
    session.

    Examples:

        -R 8080:localhost:80
        -R 0.0.0.0:3000:localhost:3000
        -R 5353:127.0.0.1:53/udp

**-g**, **\-\-gateway-ports**
:   Allow remote hosts to connect to forwarded ports. Similar to **ssh -g**.
    Binds both local (**-L**) and remote (**-R**) forwarded ports to a single dual-stack
    **[::]** socket, which accepts both IPv4 and IPv6 connections on all interfaces,
    instead of binding to loopback only.

**-X**
:   Enable untrusted X11 forwarding. Generates an untrusted X11 Security Extension cookie (via **xauth generate ... untrusted**, falling back to the display's existing cookie if the X server lacks the SECURITY extension) and forwards X11 connections through a spoofed server-side cookie.

**-Y**
:   Enable trusted X11 forwarding. Extracts the local X11 display cookie from the active display (via **xauth list**) and forwards X11 connections without X11 Security Extension restrictions.

**\-\-reconnect\-timeout** *SECS*
:   Per-session server reconnect timeout in seconds (**0** = stay alive forever).
    Sent to **etrs**(1) over SSH during bootstrap; overrides the remote config
    file and **ETR_SERVER_NETWORK_TMOUT**, and defaults to **etrs**'s compiled-in
    **345600** seconds (96 hours / 4 days) when unset. Config file equivalent:
    **reconnect_timeout** under **\[client\]**.

**\-\-connect\-timeout** *SECS*
:   Per-session initial connect timeout in seconds before the client's first
    authenticated QUIC connection (**0** = stay alive forever). Sent to
    **etrs**(1) over SSH during bootstrap; defaults to **etrs**'s compiled-in
    **60** seconds when unset. Config file equivalent: **connect_timeout**
    under **\[client\]**.

**\-\-server-path** *PATH*
:   Path to the **etrs** binary on the remote host. Defaults to **etrs**
    (relies on **PATH**), or the value of **server_path** in the config file.

**\-\-log-path** *PATH*
:   Path to the client log file. Defaults to **\$XDG_STATE_HOME/etr/etr.log**.

**\-\-server-log-path** *PATH*
:   Path to the server log file on the remote host. Defaults to **\$XDG_STATE_HOME/etr/etrs.log**.

**\-\-completions** *SHELL*
:   Print shell completion script for the given shell and exit. Supported
    shells: **bash**, **zsh**, **fish**, **elvish**, **powershell**, **nushell**.

**-h**, **\-\-help**
:   Print help and exit.

**-V**, **\-\-version**
:   Print version and exit.

# CONFIGURATION

**etr** reads a TOML config file from
**\$XDG_CONFIG_HOME/etr/config.toml** (default: **~/.config/etr/config.toml**).
All fields are optional. CLI flags take precedence over config values.

```toml
[client]
# Override SSH port (unset: defer to ssh_config / default 22)
ssh_port = 22

# Path to etrs on remote hosts (default: "etrs", relies on PATH)
server_path = "/usr/local/bin/etrs"

# Which IP version to try first: "ipv4", "ipv6" or "auto" (default)
address_family = "auto"

# Default path to the client log file
log_path = "/tmp/client.log"

# Default path to the server log file on the remote host
server_log_path = "/tmp/server.log"

# Allow remote hosts to connect to local forwarded ports (default: false)
gateway_ports = true

# Default local port forwards
forward = ["8080:localhost:80", "*:3000:localhost:3000"]

# Default remote port forwards
reverse_forward = ["9090:localhost:90"]

# Enable X11 forwarding (default: false)
x11 = false

# Enable trusted X11 forwarding (default: false)
x11_trusted = false

# Per-session server reconnect timeout in seconds (default: 345600 / 96h; 0 = forever)
reconnect_timeout = 345600

# Per-session initial connect timeout in seconds (default: 60; 0 = forever)
connect_timeout = 60
```

# FILES

**~/.config/etr/config.toml**
:   Client configuration file (XDG_CONFIG_HOME honoured).

**~/.local/state/etr/etr.log**
:   Client verbose log file written during raw-mode sessions
    (XDG_STATE_HOME honoured).

# ENVIRONMENT

**TERM**
:   Passed to the remote shell via the bootstrap protocol. Defaults to
    **xterm-256color** if unset.

**SHELL**
:   Not used by **etr** itself; used by **etrs**(1) on the server to
    determine which shell to launch.

**XDG_CONFIG_HOME**
:   Base directory for the config file. Defaults to **~/.config**.

**XDG_STATE_HOME**
:   Base directory for the log file. Defaults to **~/.local/state**.

# EXAMPLES

Connect to a remote host:

    etr user@example.com

Connect on a non-standard SSH port:

    etr -s 2222 user@example.com

Connect with verbose logging:

    etr -vv user@example.com

Prefer IPv6 for a dual-stack host (falls back to IPv4 if there is no
usable IPv6 address):

    etr -6 user@example.com

Forward a local port to a remote database:

    etr -L 5432:db.internal:5432 user@example.com

Forward a UDP port (DNS) through a jump host:

    etr -L 5353:8.8.8.8:53/udp user@jumphost

Reverse forward a remote port on the server to a local web server:

    etr -R 8080:localhost:80 user@example.com

Reverse forward allowing external connections to the server's port:

    etr -R 0.0.0.0:8080:localhost:80 user@example.com

Run a remote command under a PTY (session ends when the command exits):

    etr user@example.com 'distrobox -- btop'
    etr user@example.com ls -la /tmp

Generate zsh completions:

    etr --completions zsh > ~/.zfunc/_etr

# ESCAPE SEQUENCES

While a session is active, **etr** recognises SSH-style escape sequences at
the start of a line (after a newline or at session start):

**~.**
:   Force-disconnect and exit. Use this when the server is unreachable and
    the normal reconnect loop is not making progress.

**~~**
:   Send a literal `~` to the remote shell.

# EXIT STATUS

**0**
:   Clean disconnect.

**non-zero**
:   Connection or session error.

# SEE ALSO

**etrs**(1), **ssh**(1), **ssh_config**(5)

# BUGS

- Session state is not persisted; re-attaching from a different client
  machine is not supported.


# AUTHORS

The etr project contributors. See the source repository for details.

# LICENSE

GNU General Public License v3.0 or later.
