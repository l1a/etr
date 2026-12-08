# etr Wire Protocol

This document is the authoritative reference for the etr wire protocol as of **v0.13.0**.
Since v0.3.0, the SSH bootstrap in §2 has gained optional lines ignored by older peers, and
optional proto3 fields have been added without breaking wire compatibility (including X11
fields in `SessionOpen`/`StreamType` and, in v0.12.0, `SessionOpen.bulk_tcp` and
`SessionAccept.supports_bulk_tcp` for an auxiliary bulk-TCP QUIC connection). In v0.13.0,
the QUIC TLS 1.3 handshake adds hybrid post-quantum key exchange (`X25519MLKEM768`, falling
back to classical ECDHE for older peers without changing wire framing).

For the history of the pre-0.3.0 UDP/KEM-based protocol, see the git log.

---

## 1. Transport

etr uses **QUIC** (RFC 9000) via the [quinn](https://crates.io/crates/quinn) crate.
QUIC provides reliable, ordered, multiplexed streams with TLS 1.3 and congestion
control built in. There is no fixed well-known port; the server binds an OS-assigned
port and communicates it to the client over SSH (see §2).

Each session establishes a **primary QUIC connection** carrying Control (`0x01`),
PTY (`0x02`), X11, and UDP port-forward traffic. When both peers advertise support
(`SessionAccept.supports_bulk_tcp = true`) and TCP `-L`/`-R` forwards are configured,
the client also opens an **auxiliary bulk-TCP QUIC connection** to the same server UDP
port so bulk TCP transfers run on an independent QUIC connection driver, congestion
controller, and flow-control window (see §4.1).

---

## 2. SSH Bootstrap

Before any QUIC traffic flows, the client and server exchange credentials over an
SSH-encrypted channel. This gives the server the passkey it needs to authenticate
the first message, tells the client which QUIC port to use, and transfers the server's
ephemeral TLS certificate for pinning.

### Client → Server (SSH stdin)

```
SESSION_ID_HEX/PASSKEY/TERM\n
[KEY=VALUE\n ...]
[ETRX11:true\n]
[ETRPREFER:<4|6>\n]
[ETRRECONNECTTIMEOUT:<secs>\n]
[ETRCONNECTTIMEOUT:<secs>\n]
[ETRCMD:<command>\n]
```

The first line is required. It is followed by zero or more optional lines, each
terminated by `\n`, sent before `stdin` is closed:

| Line | Format | Description |
|------|--------|-------------|
| Header | `SESSION_ID_HEX/PASSKEY/TERM` | Required. Fields separated by `/`. |
| Env var | `KEY=VALUE` | Optional, repeatable. Sets an environment variable in the remote shell/command. Automatically includes `LANG`, `LC_*`, `COLORTERM`, and `TERM_PROGRAM*` if set on the client. |
| X11 | `ETRX11:true` | Optional, at most once. Requests X11 forwarding; the server allocates a display and listeners for the session. |
| Address family | `ETRPREFER:<4\|6>` | Optional, at most once. The client's `-4`/`-6` preference. The server applies it when resolving the targets of `-L` forwards, which it resolves on its own side. A value the server does not recognise is treated as no preference. |
| Reconnect timeout | `ETRRECONNECTTIMEOUT:<secs>` | Optional, at most once. Client's requested server reconnect timeout in seconds (`0` = stay alive forever). Ignored by older servers (contains no `=`). |
| Connect timeout | `ETRCONNECTTIMEOUT:<secs>` | Optional, at most once. Client's requested initial connect timeout in seconds before first authenticated `SessionOpen` (`0` = stay alive forever). Ignored by older servers (contains no `=`). |
| Remote command | `ETRCMD:<command>` | Optional, at most once. If present, the server runs `$SHELL -c <command>` instead of an interactive shell and sends `Disconnect` when the command exits. |

**Forward compatibility rule:** a line the server does not recognise as one of
the `ETR*:` prefixes above is treated as an env var, and an env var without a
`=` is discarded — so a newer client's extra lines are silently ignored by an
older server rather than reaching the remote environment. Equally, every
optional line is optional: a server must behave correctly when an older client
sends none of them.

| Header field | Format | Description |
|-------|--------|-------------|
| `SESSION_ID_HEX` | 32 hex chars (16 bytes) | Randomly generated session identifier |
| `PASSKEY` | printable ASCII, ≤ 64 chars | Randomly generated pre-shared secret |
| `TERM` | string | Value of `$TERM` on the client (e.g. `xterm-256color`) |

### Server → Client (SSH stdout)

```
PORT <decimal> CERT <cert_der_hex>\n
```

| Field | Description |
|-------|-------------|
| `PORT <n>` | QUIC port the server has bound |
| `CERT <hex>` | DER-encoded self-signed TLS certificate, hex-encoded |

After printing this line, the server forks: the parent exits (allowing SSH to close
cleanly), the child calls `setsid()`, redirects stdio to `/dev/null`, and runs the
session loop.

The client pins the received certificate — analogous to SSH host-key trust — and uses
it as the sole trusted root for the QUIC connection. No CA verification is performed.

---

## 3. TLS

QUIC mandates TLS 1.3. The server generates a fresh ephemeral self-signed ECDSA P-384
certificate (`SAN = "etr"`) per session using `rcgen`. The client pins the exact DER
certificate received over SSH in a fresh `rustls::RootCertStore` (standard X.509
verification against that single trust anchor; no external CA is consulted). Both endpoints
use `rustls` with the `aws-lc-rs` crypto provider (`max_early_data_size = 0` / no 0-RTT).

**Key exchange:** `X25519MLKEM768` (hybrid X25519 + ML-KEM-768) is offered first by default,
with fallback to `SECP384R1`, `X25519`, and `SECP256R1` when interoperating with older
classical-only peers. Because the `X25519MLKEM768` ClientHello key share is 1,216 bytes,
the QUIC Initial flight spans two UDP datagrams rather than one and is reassembled via
RFC 9000 CRYPTO stream framing.

**Cipher suites:** The negotiated cipher suite is one of:

- `TLS_AES_256_GCM_SHA384`
- `TLS_AES_128_GCM_SHA256`
- `TLS_CHACHA20_POLY1305_SHA256`

Selected by `rustls` (`aws-lc-rs`) based on platform capability and preference order.

---

## 4. QUIC Stream Layout

Every QUIC bidirectional stream opened by the **client** begins with a **1-byte stream
tag** identifying its purpose:

| Tag | Stream | Content |
|-----|--------|---------|
| `0x01` | Control | 4-byte-length-prefixed protobuf `Envelope` messages |
| `0x02` | PTY | Seq-numbered raw chunks (see §5.2) |
| `0x03` | Port-forward | `StreamOpen` header then raw bytes (TCP) or `UdpDatagram` envelopes (UDP) |

The server reads the tag byte and routes accordingly. Multiple forward streams (one per
TCP connection; one per UDP `-L` spec) may be open simultaneously alongside the control
and PTY streams.

### 4.1 Auxiliary Bulk-TCP QUIC Connection (`v0.12.0+`)

To prevent saturated multi-gigabit TCP forwarding from starving interactive PTY I/O or
UDP forwarding (shared QUIC congestion window, flow-control budget, and single-threaded
`ConnectionDriver` event loop), **v0.12.0+** supports isolating TCP `-L`/`-R` forward
streams onto an auxiliary QUIC connection bound to the same `etrs` UDP port:

1. **Negotiation:** The server sets `SessionAccept.supports_bulk_tcp = true` on the primary
   handshake. The client opens the auxiliary connection only if `supports_bulk_tcp == true`
   and at least one TCP `-L` or `-R` forward is configured. Older peers omit both proto3
   `bool` fields (`false`) and remain single-connection.
2. **Handshake & authentication:** The client connects to the same server UDP port with the
   same pinned TLS 1.3 certificate, opens a `0x01` control stream, and sends `SessionOpen`
   with the active `session_id`, `passkey`, and `bulk_tcp = true`. The server enforces a
   10-second QUIC handshake timeout, a 10-second `SessionOpen` read timeout, constant-time
   credential verification, and a cap of **16 concurrent pending handshakes**, then replies
   with `SessionAccept { supports_bulk_tcp: true }` (empty `last_received_seq`).
3. **Rejection & preemption close codes:**
   - `2` (`"no active primary session"`): `bulk_tcp = true` arrived when no primary
     connection is active (rejected before touching the session registry or `utmp`).
   - `1`: invalid control handshake, handshake timeout, or authentication failure.
   - `0` (`"superseded by reconnect"`): an authenticated non-bulk (`bulk_tcp = false`)
     reconnect arriving while a primary session is live **supersedes** the active
     primary connection; `etrs` closes the old primary (code `0`) and any active
     bulk connection (`"primary session ended"`, code `0`) and resumes the new primary
     immediately without waiting for the 30-second QUIC idle timeout.
   - `3` (`"primary handoff already in progress"`): non-bulk (`bulk_tcp = false`)
     connection arrived when another primary reconnect handoff is already queued.
4. **Stream restriction:** Only `0x03` forward streams with `StreamType::PORT_FORWARD` (`1`)
   and `ForwardProto::TCP` (`0`) are permitted in either direction on the bulk connection.
   The server rejects non-`0x03`, non-`PORT_FORWARD`, or UDP streams; the client enforces
   TCP-only in addition to reverse-stream authorization. Post-handshake Control (`0x01`),
   PTY (`0x02`), X11 (`StreamType::X11`), and UDP forwards remain on the primary connection.
5. **Isolation & reconnect:** Dropping or saturating the bulk connection never disrupts the
   primary session or alters registry/`utmp` state. The client reconnects the bulk
   connection in the background with exponential backoff and falls back to the primary
   connection for newly accepted TCP streams while the bulk connection is unavailable.
   Conversely, an authenticated non-bulk primary reconnect cleanly preempts a stalled
   live primary without tearing down the session. Ending the primary session (clean
   `Disconnect` or signal shutdown) closes any active bulk connection with application
   close code `0`.

---

## 5. Message Formats

### 5.1 Control stream (tag `0x01`)

After the tag byte, both directions use **4-byte big-endian length-prefixed protobuf**:

```
[4-byte len BE][protobuf bytes]
```

**Session establishment** (control stream only, in order):

```
client → server: [len][SessionOpen]
server → client: [len][SessionAccept]
```

After `SessionAccept`, both sides send `Envelope` messages on the control stream for
the lifetime of the session.

### 5.2 PTY stream (tag `0x02`)

Each chunk in both directions:

```
[8-byte seq BE][4-byte data_len BE][data]
```

`seq` starts at 1 and increments by 1 per chunk. The receiver tracks the highest
seen seq number as the `last_received_seq` watermark for replay on reconnect.

**Server → client**: PTY output (terminal bytes)  
**Client → server**: stdin keypresses

**Stdin EOF has no framing of its own.** The stream carries no "stdin is finished"
marker, and the client must **not** finish its half of the bidi stream to signal one:
the server treats the client→server direction ending as the session ending and tears
the connection down, discarding any output still in flight. When the client's local
stdin reaches EOF while a remote command is running it therefore does two things —
relays `VEOF` (`0x04`) as ordinary chunk data, then holds the stream open without
sending further chunks. `VEOF` is what makes the remote side observe EOF at all: the
server end is a PTY, which cannot be half-closed the way a pipe can, so a reader such
as `cat` would otherwise block forever. Both are client-side conventions on an
otherwise unchanged wire format; no tag or field is involved.

### 5.3 Forward stream (tag `0x03`)

After the tag byte, the client sends a length-prefixed `StreamOpen` proto, then:

- **TCP**: raw bytes flow bidirectionally until either end closes the QUIC stream.
- **UDP**: each datagram is wrapped in a length-prefixed `UdpDatagram` proto in both
  directions. `peer_addr` + `peer_port` in `UdpDatagram` carry the UDP sender address
  for last-sender reply routing.

---

## 6. Protobuf Definitions

```protobuf
syntax = "proto3";

message Envelope {
  oneof payload {
    StreamOpen     stream_open     = 3;
    StreamClose    stream_close    = 4;
    TerminalResize terminal_resize = 7;
    Heartbeat      heartbeat       = 8;
    Disconnect     disconnect      = 9;
    SessionOpen    session_open    = 10;
    SessionAccept  session_accept  = 11;
    UdpDatagram    udp_datagram    = 12;
  }
}

message SessionOpen {
  bytes                   session_id        = 1;  // 16 bytes
  string                  passkey           = 2;
  map<uint32, uint64>     last_received_seq = 3;  // per-stream watermarks
  repeated string         reverse_forwards  = 4;  // "-R" specs from the client
  bool                    gateway_ports     = 5;  // bind reverse listeners to [::] (all interfaces)
  bool                    x11_enabled       = 6;
  string                  x11_auth_proto    = 7;
  bytes                   x11_auth_cookie   = 8;
  bool                    bulk_tcp          = 9;  // auxiliary bulk-TCP QUIC connection
}

message SessionAccept {
  map<uint32, uint64>     last_received_seq = 1;  // per-stream watermarks
  bool                    supports_bulk_tcp = 2;  // server accepts bulk_tcp QUIC connections
}

message StreamOpen {
  uint32       stream_id     = 1;
  StreamType   stream_type   = 2;
  string       remote_host   = 3;  // port-forward target host
  uint32       remote_port   = 4;  // port-forward target port
  ForwardProto forward_proto = 5;  // TCP or UDP (default: TCP)
}

message StreamClose {
  uint32 stream_id  = 1;
  uint32 error_code = 2;  // 0 = clean close
}

message UdpDatagram {
  string peer_addr = 1;
  uint32 peer_port = 2;
  bytes  data      = 3;
}

message TerminalResize {
  uint32 rows = 1;
  uint32 cols = 2;
}

message Heartbeat {
  map<uint32, uint64> last_received_seq = 1;  // piggybacked ack watermarks
}

message Disconnect {}

enum StreamType {
  TERMINAL     = 0;
  PORT_FORWARD = 1;
  X11          = 2;
}

enum ForwardProto {
  TCP = 0;
  UDP = 1;
}
```

---

## 7. Session Establishment Flow

```
Client                                          Server
  │                                               │
  │  [SSH: send SESSION_ID/PASSKEY/TERM\n]        │
  │  [SSH: recv PORT <n> CERT <hex>\n]            │
  │                                               │
  │── QUIC connect (TLS 1.3, pinned cert) ───────►│
  │                                               │
  │── stream tag 0x01 ───────────────────────────►│
  │── [len][SessionOpen{                           │
  │         session_id, passkey,                   │
  │         last_received_seq,                     │
  │         reverse_forwards,    // -R specs       │
  │         gateway_ports}] ─────────────────────►│
  │                                               │  verify passkey
  │                                               │  bind reverse-forward listeners
  │                                               │  replay PTY history if reconnect
  │◄── [len][SessionAccept{last_received_seq}] ───│
  │                                               │
  │── stream tag 0x02 (PTY) ────────────────────►│
  │                                               │  server may replay missed chunks
  │                                               │  immediately after SessionAccept
  │◄══════════ live session data ════════════════►│
```

---

## 8. Reconnect

When either peer detects a dead transport (30-second QUIC `max_idle_timeout`, with
application `Heartbeat` frames every 5 seconds and QUIC keep-alives every 10 seconds),
any pending QUIC tasks fail and the client re-enters the connection loop:

1. Opens a new QUIC connection to the same server address and port.
2. Sends a new `SessionOpen` with the same `session_id` and `passkey`, and the
   current `last_received_seq` map.
3. The server matches on `session_id` + `passkey`, looks up the live session, and
   sends `SessionAccept` with its own `last_received_seq`.
4. Both sides replay unacknowledged chunks (seq > peer's watermark) on the PTY stream.
5. Port-forward streams are re-opened fresh; they are not replayed.

After SSH bootstrap, `etrs` waits up to **60 seconds** by default (`connect_timeout`;
`0` = infinite) for the client's first authenticated `SessionOpen`. Once at least one
authenticated connection has been established, the server keeps session state alive for
up to **96 hours (4 days / 345,600 seconds)** by default (`reconnect_timeout`; `0` =
infinite) after a disconnect. A reconnecting client may come from a different source
IP/port.

---

## 9. Heartbeat and Ack Piggybacking

Both sides send `Envelope { Heartbeat { last_received_seq } }` on the control stream
every 5 seconds. The `last_received_seq` map lets the sender trim its replay buffer
continuously — acknowledged history entries are discarded immediately, so in normal
use the buffer stays near zero.

The replay buffer is additionally capped at **4 MB per stream** (byte-based, oldest
entries evicted first) to bound memory if acks are delayed.

---

## 10. Disconnect

A clean disconnect is signalled by sending `Envelope { Disconnect }` on the control
stream. The receiver closes the session immediately and the `etrs` process exits.

When a shell or remote command exits on the server, `etrs` drains remaining PTY output,
closes the server→client PTY stream (`FIN`), and then sends `Disconnect` on the control
stream. On clean close, `etr` drains any remaining in-flight PTY chunks and flushes
stdout before tearing down the session.

If the connection drops without a `Disconnect` (crash, network loss), the server holds
state for the reconnect window (§8).
