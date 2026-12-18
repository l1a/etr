// SPDX-License-Identifier: GPL-3.0-or-later
//! QUIC transport helpers: certificate setup, server/client config, and
//! length-prefixed message framing for control and PTY streams.

use std::any::Any;
use std::borrow::Cow;
use std::fmt;
use std::io;
use std::sync::Arc;

use prost::Message as _;
use quinn::crypto::rustls::{
    HandshakeData as RustlsHandshakeData, QuicClientConfig, QuicServerConfig,
};
use quinn::{ClientConfig, RecvStream, SendStream, ServerConfig};
use quinn_proto::crypto::{
    ClientConfig as ProtoClientConfig, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys,
    PacketKey, ServerConfig as ProtoServerConfig, Session as ProtoSession, UnsupportedVersion,
};
use quinn_proto::transport_parameters::TransportParameters;
use quinn_proto::{ConnectError, ConnectionId, Side, TransportError};
use rcgen::generate_simple_self_signed;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use crate::protocol::Envelope;

/// Stream tag byte — first byte sent by the client on every bidi QUIC stream.
pub const TAG_CONTROL: u8 = 0x01;
pub const TAG_PTY: u8 = 0x02;
pub const TAG_FORWARD: u8 = 0x03;

/// Generate an ephemeral self-signed cert with SAN = "etr".
///
/// Returns `(cert_der, key_der)` as raw DER bytes.  The cert is transmitted
/// over the authenticated SSH channel; the client pins it so no CA is needed.
pub fn generate_self_signed_cert() -> (CertificateDer<'static>, Vec<u8>) {
    let ck = generate_simple_self_signed(vec!["etr".to_string()])
        .expect("rcgen: cert generation cannot fail");
    let cert_der = ck.cert.der().clone();
    let key_der = ck.signing_key.serialize_der();
    (cert_der, key_der)
}

/// Per-stream receive window. Safe at this size **only** on quinn-proto >= [`QUINN_PROTO_FIXED`];
/// see `high_throughput_transport` and the `quinn` floor in `Cargo.toml`.
pub const STREAM_RECEIVE_WINDOW: u32 = 4 * 1024 * 1024;

/// quinn-proto aborts the **connection** once one stream's reassembler retains more than this
/// many chunks (`assembler.rs`: `MAX_CHUNKS`). Still present in 0.11.18 — what changed is that
/// contiguous chunks are now coalesced, so the count no longer scales with the window.
pub const QUINN_ASSEMBLER_CHUNK_CAP: u32 = 1024;

/// Smallest STREAM-frame payload worth planning for: an internet-typical 1200-byte QUIC
/// datagram. Loopback frames are larger (~2 KB), which is why a loopback measurement alone will
/// happily bless a window that fails on a real network.
pub const MIN_EXPECTED_FRAME_PAYLOAD: u32 = 1200;

/// First quinn-proto release carrying quinn-rs/quinn#2814, which makes the retained-chunk count
/// self-limiting. Below this, `STREAM_RECEIVE_WINDOW` must stay under
/// `QUINN_ASSEMBLER_CHUNK_CAP * MIN_EXPECTED_FRAME_PAYLOAD`.
pub const QUINN_PROTO_FIXED: (u32, u32, u32) = (0, 11, 18);

/// QUIC transport tuning.
///
/// # `stream_receive_window` is coupled to the quinn-proto version — do not decouple them
///
/// This was 4 MB from the v0.4.x throughput work, dropped to 512 KB in v0.9.3, and restored to
/// 4 MB in v0.9.4 once the upstream defect was fixed. The history matters, because the window
/// on its own is not the safety property.
///
/// ## What went wrong
///
/// **quinn-rs/quinn#2809**, confirmed a regression by the quinn maintainers: `defragment()`
/// kept high-utilisation *contiguous* buffers as separate entries, and the guard counted
/// retained buffers rather than genuine gaps. A stream with **no actual gaps at all** could
/// therefore trip `TooManyChunks`, which becomes `TransportError::INTERNAL_ERROR` — and RFC 9000
/// scopes that to the **connection**. In etr that meant a saturated `-L`/`-R` forward tore down
/// every other forward *and* the user's interactive shell.
///
/// The trigger was ordinary TCP back-pressure, not loss: a relay blocked in `write_all` stops
/// draining its QUIC stream, quinn buffers up to the window as one chunk per frame, and 4 MB is
/// ~3500 chunks at a 1200-byte frame against a 1024 cap. Measured across every failing run, the
/// kernel's UDP `RcvbufErrors`/`SndbufErrors` were **0** — there was never any packet loss.
///
/// ## Why 4 MB is safe again
///
/// **quinn-proto 0.11.18** carries the fix (#2814). `defragment()` now computes
/// `min_chunk_size = max(buffered / MAX_CHUNKS, MIN_RETAINED_CHUNK_SIZE)` and only keeps a
/// chunk separate when it is at least that large; everything smaller is coalesced into its
/// contiguous run. **The retained count is therefore self-limiting by arithmetic** — as buffered
/// data grows, the minimum retained chunk size grows with it — so it no longer scales with the
/// window. That is a structural fix upstream, not a bigger limit.
///
/// Verified here before restoring the window: 4 MB survives 3/3 twelve-second saturating runs on
/// 0.11.18 (~3.0 Gb/s), and the full five-stream soak — two saturating TCP forwards plus two
/// unpaced UDP floods offering ~1.9 Gb/s each, ~6.2 Gb/s total — completes 32 s with every flow
/// intact and the shell responsive. The same configuration on 0.11.15 died in under 0.1 s, 5/5.
///
/// ## The coupling, and where it is enforced
///
/// A 4 MB window is safe **only** on a quinn-proto that coalesces, so `Cargo.toml` requires
/// `quinn = "0.11.12"` — the first release depending on quinn-proto >= 0.11.18. cargo then
/// cannot resolve a vulnerable pair at all, which is a stronger guarantee than a test: verified
/// by `cargo update -p quinn --precise 0.11.11` being refused.
///
/// Two test-shaped guards were tried first and rejected as unfit — one could never fail, the
/// other passed on the broken version too. The reasoning is recorded in `transport_bounds_tests`
/// because "we tried a test and it did not discriminate" is worth more than a silent absence.
///
/// ## Two things that looked like fixes and were not
///
/// Both implemented, measured and reverted during the v0.9.3 investigation: enlarging the UDP
/// socket buffers, and shrinking `send_window`. Each only reduces how much data is in flight, so
/// they moved the threshold (one forward went from 2.5 s to 30.7 s of survival) without bounding
/// the chunk count. Kept here because the reasoning was wrong in an instructive way: a fix that
/// relocates a limit is not a fix.
///
/// # The other values
///
/// Connection window 32 MB and send window 32 MB: they bound bytes, not chunks, and neither
/// participated in this failure.
///
/// Idle timeout 30 s, with application heartbeats every 5 s; keep-alive 10 s so NAT mappings
/// stay open when no data is in flight.
fn high_throughput_transport() -> Arc<quinn::TransportConfig> {
    use std::time::Duration;
    let mut t = quinn::TransportConfig::default();
    t.stream_receive_window(
        quinn::VarInt::from_u32(STREAM_RECEIVE_WINDOW), // per stream
    );
    t.receive_window(
        quinn::VarInt::from_u32(32 * 1024 * 1024), // 32 MB connection
    );
    t.send_window(32 * 1024 * 1024); // 32 MB send budget
    // 30 000 ms = 30 s.  Heartbeats every 5 s reset the timer during normal
    // use; the timeout fires only when the peer truly stops responding.
    t.max_idle_timeout(Some(quinn::VarInt::from_u32(30_000).into()));
    t.keep_alive_interval(Some(Duration::from_secs(10)));
    Arc::new(t)
}

/// Return the explicit `aws-lc-rs` crypto provider for TLS 1.3 / QUIC.
///
/// `quinn-proto`'s `configured_provider()` selects `ring` whenever Cargo feature unification
/// enables `rustls-ring`, which would silently disable hybrid post-quantum key exchange
/// (`X25519MLKEM768`). Supplying `aws_lc_rs::default_provider()` explicitly makes our
/// key-exchange groups invariant to transitive features.
fn tls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

fn tls_server_config(
    cert: CertificateDer<'static>,
    key_der: Vec<u8>,
) -> io::Result<rustls::ServerConfig> {
    let key = PrivateKeyDer::Pkcs8(key_der.into());
    rustls::ServerConfig::builder_with_provider(tls_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn tls_client_config(cert: CertificateDer<'static>) -> io::Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(cert)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(rustls::ClientConfig::builder_with_provider(tls_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Return the IANA name for a TLS cipher suite (`TLS_AES_256_GCM_SHA384`, etc.).
pub fn cipher_suite_name(cs: rustls::CipherSuite) -> Cow<'static, str> {
    match cs {
        rustls::CipherSuite::TLS13_AES_256_GCM_SHA384 => "TLS_AES_256_GCM_SHA384".into(),
        rustls::CipherSuite::TLS13_AES_128_GCM_SHA256 => "TLS_AES_128_GCM_SHA256".into(),
        rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => {
            "TLS_CHACHA20_POLY1305_SHA256".into()
        }
        other => format!("{other:?}").into(),
    }
}

/// Key-exchange groups and TLS 1.3 cipher suites offered by an endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedTls {
    /// Offered key-exchange groups in preference order.
    pub key_exchange_groups: Vec<rustls::NamedGroup>,
    /// Offered TLS 1.3 cipher suites in preference order.
    pub cipher_suites: Vec<rustls::CipherSuite>,
}

impl OfferedTls {
    /// Format as `TLS 1.3/QUIC offered (<label>): kx=<groups> ciphers=<suites>`.
    pub fn format_with_label(&self, label: &str) -> String {
        let kx = if self.key_exchange_groups.is_empty() {
            "(none)".to_string()
        } else {
            self.key_exchange_groups
                .iter()
                .map(|g| format!("{g:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let ciphers = if self.cipher_suites.is_empty() {
            "(none)".to_string()
        } else {
            self.cipher_suites
                .iter()
                .map(|&cs| cipher_suite_name(cs))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!("TLS 1.3/QUIC offered ({label}): kx={kx} ciphers={ciphers}")
    }
}

/// Negotiated TLS 1.3 parameters captured from a verified QUIC handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedTls {
    /// Negotiated TLS 1.3 key-exchange group (e.g., `X25519MLKEM768` or `secp384r1`).
    pub key_exchange: rustls::NamedGroup,
    /// Negotiated TLS 1.3 cipher suite (e.g., `TLS13_AES_256_GCM_SHA384`).
    pub cipher_suite: rustls::CipherSuite,
    /// Key-exchange group selected in a preceding `HelloRetryRequest`, if one occurred.
    pub hello_retry_group: Option<rustls::NamedGroup>,
}

impl NegotiatedTls {
    /// Return the IANA name for the negotiated TLS 1.3 cipher suite.
    pub fn cipher_suite_name(&self) -> Cow<'static, str> {
        cipher_suite_name(self.cipher_suite)
    }

    /// Return the human-readable name for the negotiated key-exchange group.
    pub fn key_exchange_name(&self) -> String {
        format!("{:?}", self.key_exchange)
    }
}

impl fmt::Display for NegotiatedTls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.hello_retry_group {
            Some(_) => write!(
                f,
                "TLS 1.3/QUIC negotiated: kx={} cipher={} (cert-pinned, after HelloRetryRequest)",
                self.key_exchange_name(),
                self.cipher_suite_name()
            ),
            None => write!(
                f,
                "TLS 1.3/QUIC negotiated: kx={} cipher={} (cert-pinned)",
                self.key_exchange_name(),
                self.cipher_suite_name()
            ),
        }
    }
}

/// Handshake metadata exposed by `etr`'s delegating QUIC crypto session.
#[derive(Debug, Clone)]
pub struct QuicHandshakeData {
    /// Negotiated ALPN protocol, if any.
    pub protocol: Option<Vec<u8>>,
    /// Client SNI server name seen by the server, if any.
    pub server_name: Option<String>,
    /// Key-exchange group and cipher suite negotiated in the verified TLS 1.3 `ServerHello`.
    pub negotiated_tls: Option<NegotiatedTls>,
    /// Key-exchange groups and cipher suites offered by the client in `ClientHello` (server side).
    pub peer_offered_tls: Option<OfferedTls>,
}

const HANDSHAKE_TYPE_CLIENT_HELLO: u8 = 0x01;
const HANDSHAKE_TYPE_SERVER_HELLO: u8 = 0x02;
const EXT_SUPPORTED_GROUPS: u16 = 0x000a;
const EXT_KEY_SHARE: u16 = 0x0033;
const TLS_EMPTY_RENEGOTIATION_INFO_SCSV: u16 = 0x00ff;
const MAX_HANDSHAKE_OBS_BUF: usize = 16 * 1024;
/// RFC 8446 §4.1.3 sentinel `ServerHello.random` identifying a `HelloRetryRequest`.
const HELLO_RETRY_REQUEST_RANDOM: [u8; 32] = [
    0xCF, 0x21, 0xAD, 0x74, 0xE5, 0x9A, 0x61, 0x11, 0xBE, 0x1D, 0x8C, 0x02, 0x1E, 0x65, 0xB8, 0x91,
    0xC2, 0xA2, 0x11, 0x16, 0x7A, 0xBB, 0x8C, 0x5E, 0x07, 0x9E, 0x09, 0xE2, 0xC8, 0xA8, 0x33, 0x9C,
];

/// Bounded TLS handshake message reassembler shared by client/server passive observers.
#[derive(Debug, Default)]
struct HandshakeFrameBuffer {
    buf: Vec<u8>,
    done: bool,
}

impl HandshakeFrameBuffer {
    fn push(&mut self, chunk: &[u8]) -> bool {
        if self.done || chunk.is_empty() {
            return false;
        }
        if self.buf.len().saturating_add(chunk.len()) > MAX_HANDSHAKE_OBS_BUF {
            self.finish();
            return false;
        }
        self.buf.extend_from_slice(chunk);
        true
    }

    /// Return `Some(total_len)` when a complete handshake message of `expected_type`
    /// sits at the front of `self.buf`, `None` when waiting for more fragments or done.
    fn next_frame(&mut self, expected_type: u8) -> Option<usize> {
        if self.buf.len() < 4 {
            return None;
        }
        if self.buf[0] != expected_type {
            self.finish();
            return None;
        }
        let body_len = u32::from_be_bytes([0, self.buf[1], self.buf[2], self.buf[3]]) as usize;
        let Some(total_len) = 4usize.checked_add(body_len) else {
            self.finish();
            return None;
        };
        if total_len > MAX_HANDSHAKE_OBS_BUF {
            self.finish();
            return None;
        }
        if self.buf.len() < total_len {
            // Wait for remaining CRYPTO fragments (X25519MLKEM768 messages exceed 1 KB).
            return None;
        }
        Some(total_len)
    }

    fn finish(&mut self) {
        self.buf.clear();
        self.buf.shrink_to_fit();
        self.done = true;
    }
}

/// Scan a TLS extensions block (`type: u16 | len: u16 | data`) and return `target_type`'s slice.
/// Returns `Err(())` if any extension header or length overruns `exts`.
fn find_tls_extension(exts: &[u8], target_type: u16) -> Result<Option<&[u8]>, ()> {
    let mut off = 0usize;
    let mut found = None;
    while off < exts.len() {
        if off + 4 > exts.len() {
            return Err(());
        }
        let ext_type = u16::from_be_bytes([exts[off], exts[off + 1]]);
        let ext_len = u16::from_be_bytes([exts[off + 2], exts[off + 3]]) as usize;
        off += 4;
        let next_off = off.checked_add(ext_len).ok_or(())?;
        if next_off > exts.len() {
            return Err(());
        }
        if ext_type == target_type && found.is_none() {
            found = Some(&exts[off..next_off]);
        }
        off = next_off;
    }
    Ok(found)
}

#[derive(Debug, PartialEq, Eq)]
enum ServerHelloOutcome {
    Negotiated {
        key_exchange: rustls::NamedGroup,
        cipher_suite: rustls::CipherSuite,
    },
    HelloRetryRequest(Option<rustls::NamedGroup>),
    Malformed,
}

/// Passively reassembles incoming (client) or outgoing (server) TLS 1.3 handshake bytes
/// until the non-HRR `ServerHello` has been observed, then frees its buffer immediately.
#[derive(Debug, Default)]
struct ServerHelloObserver {
    frame: HandshakeFrameBuffer,
    hrr_group: Option<rustls::NamedGroup>,
    negotiated: Option<NegotiatedTls>,
}

impl ServerHelloObserver {
    fn observe(&mut self, chunk: &[u8]) {
        if !self.frame.push(chunk) {
            return;
        }
        while let Some(total_len) = self.frame.next_frame(HANDSHAKE_TYPE_SERVER_HELLO) {
            match parse_server_hello(&self.frame.buf[4..total_len]) {
                ServerHelloOutcome::Negotiated {
                    key_exchange,
                    cipher_suite,
                } => {
                    self.negotiated = Some(NegotiatedTls {
                        key_exchange,
                        cipher_suite,
                        hello_retry_group: self.hrr_group,
                    });
                    self.frame.finish();
                    return;
                }
                ServerHelloOutcome::HelloRetryRequest(selected) => {
                    // Record HRR and keep observing for the real ServerHello that follows.
                    if selected.is_some() {
                        self.hrr_group = selected;
                    }
                    self.frame.buf.drain(..total_len);
                }
                ServerHelloOutcome::Malformed => {
                    self.frame.finish();
                    return;
                }
            }
        }
    }
}

fn parse_server_hello(body: &[u8]) -> ServerHelloOutcome {
    // legacy_version (2) + random (32) + legacy_session_id_echo_len (1)
    if body.len() < 35 {
        return ServerHelloOutcome::Malformed;
    }
    let is_hrr = body[2..34] == HELLO_RETRY_REQUEST_RANDOM;
    let sid_len = body[34] as usize;
    if sid_len > 32 {
        return ServerHelloOutcome::Malformed;
    }
    let Some(pos) = 35usize.checked_add(sid_len) else {
        return ServerHelloOutcome::Malformed;
    };
    // cipher_suite (2) + legacy_compression_method (1) + extensions_len (2)
    if body.len() < pos + 5 || body[pos + 2] != 0 {
        return ServerHelloOutcome::Malformed;
    }
    let cipher_raw = u16::from_be_bytes([body[pos], body[pos + 1]]);
    let ext_total = u16::from_be_bytes([body[pos + 3], body[pos + 4]]) as usize;
    let ext_start = pos + 5;
    let Some(ext_end) = ext_start.checked_add(ext_total) else {
        return ServerHelloOutcome::Malformed;
    };
    if ext_end != body.len() {
        return ServerHelloOutcome::Malformed;
    }

    let Ok(ks_opt) = find_tls_extension(&body[ext_start..ext_end], EXT_KEY_SHARE) else {
        return ServerHelloOutcome::Malformed;
    };

    if is_hrr {
        let selected = ks_opt.and_then(|ks| {
            (ks.len() == 2).then(|| rustls::NamedGroup::from(u16::from_be_bytes([ks[0], ks[1]])))
        });
        return ServerHelloOutcome::HelloRetryRequest(selected);
    }

    let Some(ks) = ks_opt else {
        return ServerHelloOutcome::Malformed;
    };
    if ks.len() < 4 {
        return ServerHelloOutcome::Malformed;
    }
    let group_raw = u16::from_be_bytes([ks[0], ks[1]]);
    let key_len = u16::from_be_bytes([ks[2], ks[3]]) as usize;
    if key_len == 0 || 4 + key_len != ks.len() {
        return ServerHelloOutcome::Malformed;
    }
    ServerHelloOutcome::Negotiated {
        key_exchange: rustls::NamedGroup::from(group_raw),
        cipher_suite: rustls::CipherSuite::from(cipher_raw),
    }
}

/// Passively captures the peer's initial `ClientHello` offered groups and cipher suites
/// on the server side, then frees its buffer immediately.
#[derive(Debug, Default)]
struct ClientHelloObserver {
    frame: HandshakeFrameBuffer,
    offered: Option<OfferedTls>,
}

impl ClientHelloObserver {
    fn observe(&mut self, chunk: &[u8]) {
        if !self.frame.push(chunk) {
            return;
        }
        let Some(total_len) = self.frame.next_frame(HANDSHAKE_TYPE_CLIENT_HELLO) else {
            return;
        };
        self.offered = parse_client_hello(&self.frame.buf[4..total_len]);
        self.frame.finish();
    }
}

fn parse_client_hello(body: &[u8]) -> Option<OfferedTls> {
    // legacy_version (2) + random (32) + legacy_session_id_len (1)
    if body.len() < 35 {
        return None;
    }
    let sid_len = body[34] as usize;
    if sid_len > 32 {
        return None;
    }
    let mut pos = 35usize.checked_add(sid_len)?;

    // cipher_suites: len (2) + bytes (even, >= 2)
    if body.len() < pos + 2 {
        return None;
    }
    let cs_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    if cs_len < 2 || !cs_len.is_multiple_of(2) || body.len() < pos.checked_add(cs_len)? {
        return None;
    }
    let mut cipher_suites = Vec::with_capacity(cs_len / 2);
    for &pair in body[pos..pos + cs_len].as_chunks::<2>().0 {
        let raw = u16::from_be_bytes(pair);
        if raw != TLS_EMPTY_RENEGOTIATION_INFO_SCSV {
            cipher_suites.push(rustls::CipherSuite::from(raw));
        }
    }
    pos += cs_len;

    // legacy_compression_methods: len (1) + bytes (>= 1)
    if body.len() < pos + 1 {
        return None;
    }
    let comp_len = body[pos] as usize;
    pos += 1;
    if comp_len == 0 || body.len() < pos.checked_add(comp_len)? {
        return None;
    }
    pos += comp_len;

    // extensions: len (2) + exact remaining bytes
    if body.len() < pos + 2 {
        return None;
    }
    let ext_total = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    let ext_start = pos + 2;
    let ext_end = ext_start.checked_add(ext_total)?;
    if ext_end != body.len() {
        return None;
    }

    let sg_ext = find_tls_extension(&body[ext_start..ext_end], EXT_SUPPORTED_GROUPS).ok()?;
    let mut key_exchange_groups = Vec::new();
    if let Some(sg) = sg_ext {
        if sg.len() < 2 {
            return None;
        }
        let sg_len = u16::from_be_bytes([sg[0], sg[1]]) as usize;
        if !sg_len.is_multiple_of(2) || 2 + sg_len != sg.len() {
            return None;
        }
        for &pair in sg[2..].as_chunks::<2>().0 {
            let raw = u16::from_be_bytes(pair);
            key_exchange_groups.push(rustls::NamedGroup::from(raw));
        }
    }

    Some(OfferedTls {
        key_exchange_groups,
        cipher_suites,
    })
}

/// Delegating wrapper around `QuicClientConfig` that attaches [`ObservingSession`].
struct ObservingClientConfig(Arc<QuicClientConfig>);

impl ProtoClientConfig for ObservingClientConfig {
    fn start_session(
        self: Arc<Self>,
        version: u32,
        server_name: &str,
        params: &TransportParameters,
    ) -> Result<Box<dyn ProtoSession>, ConnectError> {
        let inner = Arc::clone(&self.0).start_session(version, server_name, params)?;
        Ok(Box::new(ObservingSession {
            inner,
            side: Side::Client,
            server_hello_observer: ServerHelloObserver::default(),
            client_hello_observer: ClientHelloObserver::default(),
        }))
    }
}

/// Delegating wrapper around `QuicServerConfig` that attaches [`ObservingSession`].
struct ObservingServerConfig(Arc<QuicServerConfig>);

impl ProtoServerConfig for ObservingServerConfig {
    fn initial_keys(
        &self,
        version: u32,
        dst_cid: &ConnectionId,
    ) -> Result<Keys, UnsupportedVersion> {
        self.0.initial_keys(version, dst_cid)
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: &ConnectionId, packet: &[u8]) -> [u8; 16] {
        self.0.retry_tag(version, orig_dst_cid, packet)
    }

    fn start_session(
        self: Arc<Self>,
        version: u32,
        params: &TransportParameters,
    ) -> Box<dyn ProtoSession> {
        let inner = Arc::clone(&self.0).start_session(version, params);
        Box::new(ObservingSession {
            inner,
            side: Side::Server,
            server_hello_observer: ServerHelloObserver::default(),
            client_hello_observer: ClientHelloObserver::default(),
        })
    }
}

/// Delegating `quinn_proto::crypto::Session` that observes the TLS 1.3 handshake messages
/// while leaving all cryptographic operations untouched inside `quinn`'s `TlsSession`.
struct ObservingSession {
    inner: Box<dyn ProtoSession>,
    side: Side,
    server_hello_observer: ServerHelloObserver,
    client_hello_observer: ClientHelloObserver,
}

impl ProtoSession for ObservingSession {
    fn initial_keys(&self, dst_cid: &ConnectionId, side: Side) -> Keys {
        self.inner.initial_keys(dst_cid, side)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        let inner = self.inner.handshake_data()?;
        let (protocol, server_name) = match inner.downcast::<RustlsHandshakeData>() {
            Ok(data) => (data.protocol, data.server_name),
            Err(_) => (None, None),
        };
        Some(Box::new(QuicHandshakeData {
            protocol,
            server_name,
            negotiated_tls: self.server_hello_observer.negotiated,
            peer_offered_tls: self.client_hello_observer.offered.clone(),
        }))
    }

    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        self.inner.peer_identity()
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn PacketKey>)> {
        self.inner.early_crypto()
    }

    fn early_data_accepted(&self) -> Option<bool> {
        self.inner.early_data_accepted()
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    fn read_handshake(&mut self, buf: &[u8]) -> Result<bool, TransportError> {
        // Validate via rustls before observing so malformed frames are never recorded.
        let ready = self.inner.read_handshake(buf)?;
        match self.side {
            Side::Client => self.server_hello_observer.observe(buf),
            Side::Server => self.client_hello_observer.observe(buf),
        }
        Ok(ready)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        self.inner.transport_parameters()
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        let start = buf.len();
        let keys = self.inner.write_handshake(buf);
        if self.side == Side::Server && buf.len() > start {
            self.server_hello_observer.observe(&buf[start..]);
        }
        keys
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        self.inner.next_1rtt_keys()
    }

    fn is_valid_retry(&self, orig_dst_cid: &ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        self.inner.is_valid_retry(orig_dst_cid, header, payload)
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.inner.export_keying_material(output, label, context)
    }
}

/// Build a [`quinn::ServerConfig`] from the given cert + PKCS#8 key.
///
/// Explicitly installs the `aws-lc-rs` provider (`X25519MLKEM768` preferred with
/// `SECP384R1` / `X25519` / `SECP256R1` fallback) and leaves 0-RTT early data disabled.
pub fn server_config(cert: CertificateDer<'static>, key_der: Vec<u8>) -> io::Result<ServerConfig> {
    let tls = tls_server_config(cert, key_der)?;
    let quic_crypto = QuicServerConfig::try_from(tls)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut cfg = ServerConfig::with_crypto(Arc::new(ObservingServerConfig(Arc::new(quic_crypto))));
    cfg.transport_config(high_throughput_transport());
    Ok(cfg)
}

/// Build a [`quinn::ClientConfig`] that trusts exactly the supplied DER cert.
///
/// Because the cert was received over the authenticated SSH channel, this is
/// equivalent to SSH host-key pinning — no CA verification is needed. Explicitly
/// installs the `aws-lc-rs` provider (`X25519MLKEM768` preferred with classical fallback)
/// and leaves 0-RTT early data disabled.
pub fn client_config(cert: CertificateDer<'static>) -> io::Result<ClientConfig> {
    let tls = tls_client_config(cert)?;
    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut cfg = ClientConfig::new(Arc::new(ObservingClientConfig(Arc::new(quic_crypto))));
    cfg.transport_config(high_throughput_transport());
    Ok(cfg)
}

/// Return the key-exchange groups and TLS 1.3 cipher suites configured on the local
/// `aws-lc-rs` crypto provider.
pub fn local_offered_tls() -> OfferedTls {
    let provider = tls_provider();
    OfferedTls {
        key_exchange_groups: provider.kx_groups.iter().map(|g| g.name()).collect(),
        cipher_suites: provider
            .cipher_suites
            .iter()
            .filter(|cs| cs.tls13().is_some())
            .map(|cs| cs.suite())
            .collect(),
    }
}

/// Format the local endpoint's offered TLS 1.3 key-exchange groups and cipher suites.
pub fn format_local_offered_tls_info() -> String {
    local_offered_tls().format_with_label("local")
}

/// Return the key-exchange groups and cipher suites offered by the connecting peer in
/// its `ClientHello`, when available (server side).
pub fn peer_offered_tls(conn: &quinn::Connection) -> Option<OfferedTls> {
    let data = conn
        .handshake_data()?
        .downcast::<QuicHandshakeData>()
        .ok()?;
    data.peer_offered_tls
}

/// Format the connecting peer's offered TLS 1.3 key-exchange groups and cipher suites,
/// if available (server side).
pub fn format_peer_offered_tls_info(conn: &quinn::Connection) -> Option<String> {
    peer_offered_tls(conn).map(|o| o.format_with_label("peer"))
}

/// Return the negotiated TLS 1.3 key-exchange group and cipher suite for an established
/// QUIC connection, or `None` if unavailable.
pub fn negotiated_tls(conn: &quinn::Connection) -> Option<NegotiatedTls> {
    let data = conn
        .handshake_data()?
        .downcast::<QuicHandshakeData>()
        .ok()?;
    data.negotiated_tls
}

/// Format a one-line summary of the actual TLS 1.3 parameters negotiated on `conn`,
/// falling back to [`tls_info()`] if per-connection parameters are unavailable.
pub fn format_connection_tls_info(conn: &quinn::Connection) -> String {
    negotiated_tls(conn)
        .map(|tls| tls.to_string())
        .unwrap_or_else(|| tls_info().to_string())
}

/// A one-line description of the static configured TLS parameters for QUIC connections.
///
/// Used as a fallback when per-connection [`negotiated_tls()`] details are unavailable.
pub fn tls_info() -> &'static str {
    "TLS 1.3/QUIC \
     (X25519MLKEM768 / SECP384R1 / X25519 / SECP256R1, \
     AES-256-GCM-SHA384 | AES-128-GCM-SHA256 | ChaCha20-Poly1305-SHA256, \
     cert-pinned)"
}

/// Read the 1-byte stream tag from a recv stream.
pub async fn read_tag(recv: &mut RecvStream) -> io::Result<u8> {
    let mut buf = [0u8; 1];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
    Ok(buf[0])
}

/// Write a 4-byte-length-prefixed protobuf [`Envelope`] to a send stream.
///
/// The length prefix and the body go out in **one** `write_all`. They used to be two, which
/// doubled the number of stream writes for every message on every stream. That matters most on
/// the UDP forward path, where one message is one datagram — but it is free everywhere else too,
/// and the v0.4.x throughput work already recorded the general lesson for this codebase: "more
/// syscalls, not fewer copies, determines throughput here".
pub async fn write_msg(send: &mut SendStream, env: &Envelope) -> io::Result<()> {
    let body_len = env.encoded_len();
    let mut framed = Vec::with_capacity(4 + body_len);
    framed.extend_from_slice(&(body_len as u32).to_be_bytes());
    env.encode(&mut framed)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_framed(send, &framed).await
}

/// Write an already-framed `[4-byte big-endian length][body]` message.
///
/// This is the escape hatch for hot paths that build their own frame to avoid per-message
/// allocation — see [`forward::UdpFrameEncoder`](crate::forward::UdpFrameEncoder). The bytes
/// must already carry the length prefix; nothing here inspects or adds one.
pub async fn write_framed(send: &mut SendStream, framed: &[u8]) -> io::Result<()> {
    send.write_all(framed)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))
}

/// Read a 4-byte-length-prefixed protobuf [`Envelope`] from a recv stream.
///
/// Returns `Ok(None)` when the peer cleanly closed the stream.
pub async fn read_msg(recv: &mut RecvStream) -> io::Result<Option<Envelope>> {
    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(_)) => return Ok(None),
        Err(e) => return Err(io::Error::new(io::ErrorKind::BrokenPipe, e.to_string())),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > 4 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "control message too large",
        ));
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
    Envelope::decode(buf.as_slice())
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Write a PTY/stdin chunk: `[8-byte seq big-endian][4-byte data_len][data]`.
pub async fn write_pty_chunk(send: &mut SendStream, seq: u64, data: &[u8]) -> io::Result<()> {
    let mut hdr = [0u8; 12];
    hdr[..8].copy_from_slice(&seq.to_be_bytes());
    hdr[8..12].copy_from_slice(&(data.len() as u32).to_be_bytes());
    send.write_all(&hdr)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
    send.write_all(data)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
    Ok(())
}

/// Read a PTY/stdin chunk: `[8-byte seq][4-byte data_len][data]`.
///
/// Returns `Ok(None)` on clean stream close.
pub async fn read_pty_chunk(recv: &mut RecvStream) -> io::Result<Option<(u64, Vec<u8>)>> {
    let mut hdr = [0u8; 12];
    match recv.read_exact(&mut hdr).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(_)) => return Ok(None),
        Err(e) => return Err(io::Error::new(io::ErrorKind::BrokenPipe, e.to_string())),
    }
    let seq = u64::from_be_bytes(hdr[..8].try_into().unwrap());
    let len = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
    if len > 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PTY chunk too large",
        ));
    }
    let mut data = vec![0u8; len];
    recv.read_exact(&mut data)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::BrokenPipe, e.to_string()))?;
    Ok(Some((seq, data)))
}

/// Compare two byte slices in constant time (when lengths match).
///
/// Prevents timing side-channels when verifying session passkeys and X11 authentication
/// cookies: standard slice `==` / `!=` short-circuits on the first differing byte.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Heartbeat, Payload};

    fn make_endpoints() -> (quinn::Endpoint, quinn::Endpoint) {
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = server_config(cert.clone(), key).unwrap();
        let cli_cfg = client_config(cert).unwrap();

        let server_ep = quinn::Endpoint::server(srv_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let mut client_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client_ep.set_default_client_config(cli_cfg);
        (server_ep, client_ep)
    }

    #[test]
    fn test_cert_and_config_creation() {
        let (cert, key) = generate_self_signed_cert();
        let _srv = server_config(cert.clone(), key).unwrap();
        let _cli = client_config(cert).unwrap();
    }

    // Spawn the server side of the test as a separate task so the tokio
    // scheduler can interleave the quinn background tasks with the test body.
    // Using tokio::join! in a single task can deadlock because quinn's internal
    // tasks share the same single-threaded test runtime.
    #[tokio::test]
    async fn test_write_read_msg_round_trip() {
        let (server_ep, client_ep) = make_endpoints();
        let server_addr = server_ep.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let conn = server_ep
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            let (_, mut recv) = conn.accept_bi().await.unwrap();
            read_msg(&mut recv).await.unwrap().unwrap()
        });

        let conn = client_ep
            .connect(server_addr, "etr")
            .unwrap()
            .await
            .unwrap();
        let (mut send, _) = conn.open_bi().await.unwrap();

        let env = Envelope {
            payload: Some(Payload::Heartbeat(Heartbeat::default())),
        };
        write_msg(&mut send, &env).await.unwrap();
        let got = srv_task.await.unwrap();
        assert_eq!(got, env);
    }

    #[tokio::test]
    async fn test_write_read_pty_chunk_round_trip() {
        let (server_ep, client_ep) = make_endpoints();
        let server_addr = server_ep.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let conn = server_ep
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            let (_, mut recv) = conn.accept_bi().await.unwrap();
            read_pty_chunk(&mut recv).await.unwrap().unwrap()
        });

        let conn = client_ep
            .connect(server_addr, "etr")
            .unwrap()
            .await
            .unwrap();
        let (mut send, _) = conn.open_bi().await.unwrap();

        write_pty_chunk(&mut send, 42, b"hello pty").await.unwrap();
        let (seq, data) = srv_task.await.unwrap();
        assert_eq!(seq, 42);
        assert_eq!(&data, b"hello pty");
    }

    #[tokio::test]
    async fn test_read_tag_round_trip() {
        let (server_ep, client_ep) = make_endpoints();
        let server_addr = server_ep.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let conn = server_ep
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            let (_, mut recv) = conn.accept_bi().await.unwrap();
            read_tag(&mut recv).await.unwrap()
        });

        let conn = client_ep
            .connect(server_addr, "etr")
            .unwrap()
            .await
            .unwrap();
        let (mut send, _) = conn.open_bi().await.unwrap();
        send.write_all(&[TAG_FORWARD]).await.unwrap();
        let tag = srv_task.await.unwrap();
        assert_eq!(tag, TAG_FORWARD);
    }

    #[tokio::test]
    async fn test_read_msg_rejects_oversized_message() {
        let (server_ep, client_ep) = make_endpoints();
        let server_addr = server_ep.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let conn = server_ep
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            let (_, mut recv) = conn.accept_bi().await.unwrap();
            read_msg(&mut recv).await
        });

        let conn = client_ep
            .connect(server_addr, "etr")
            .unwrap()
            .await
            .unwrap();
        let (mut send, _) = conn.open_bi().await.unwrap();
        // Send a length prefix of 4 MB + 1 byte — just over the limit.
        let oversized_len: u32 = 4 * 1024 * 1024 + 1;
        send.write_all(&oversized_len.to_be_bytes()).await.unwrap();

        let result = srv_task.await.unwrap();
        assert!(result.is_err(), "expected error for oversized message");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn test_read_pty_chunk_rejects_oversized_chunk() {
        let (server_ep, client_ep) = make_endpoints();
        let server_addr = server_ep.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let conn = server_ep
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            let (_, mut recv) = conn.accept_bi().await.unwrap();
            read_pty_chunk(&mut recv).await
        });

        let conn = client_ep
            .connect(server_addr, "etr")
            .unwrap()
            .await
            .unwrap();
        let (mut send, _) = conn.open_bi().await.unwrap();
        // Header: seq=1, len=1 MB + 1 — just over the PTY chunk limit.
        let mut hdr = [0u8; 12];
        hdr[..8].copy_from_slice(&1u64.to_be_bytes());
        let oversized_len: u32 = 1024 * 1024 + 1;
        hdr[8..12].copy_from_slice(&oversized_len.to_be_bytes());
        send.write_all(&hdr).await.unwrap();

        let result = srv_task.await.unwrap();
        assert!(result.is_err(), "expected error for oversized PTY chunk");
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq(
            b"secret-passkey-123",
            b"secret-passkey-123"
        ));
        assert!(!constant_time_eq(
            b"secret-passkey-123",
            b"secret-passkey-124"
        ));
        assert!(!constant_time_eq(
            b"secret-passkey-123",
            b"Xecret-passkey-123"
        ));
        assert!(!constant_time_eq(b"short", b"longer"));
        assert!(constant_time_eq(b"", b""));
    }

    fn drain_tls_to_buf<S: rustls::SideData>(
        conn: &mut rustls::ConnectionCommon<S>,
        buf: &mut Vec<u8>,
    ) {
        while conn.wants_write() {
            conn.write_tls(buf).unwrap();
        }
    }

    fn feed_tls_from_buf<S: rustls::SideData>(conn: &mut rustls::ConnectionCommon<S>, buf: &[u8]) {
        let mut cursor = io::Cursor::new(buf);
        while (cursor.position() as usize) < buf.len() {
            let n = conn.read_tls(&mut cursor).unwrap();
            if n == 0 {
                break;
            }
            conn.process_new_packets().unwrap();
        }
    }

    #[test]
    fn test_tls_negotiates_x25519_mlkem768_and_aes256() {
        let (cert, key) = generate_self_signed_cert();
        let tls_srv = Arc::new(tls_server_config(cert.clone(), key).unwrap());
        let tls_cli = Arc::new(tls_client_config(cert).unwrap());

        let mut server = rustls::ServerConnection::new(tls_srv).unwrap();
        let mut client = rustls::ClientConnection::new(tls_cli, "etr".try_into().unwrap()).unwrap();

        let mut c2s = Vec::new();
        let mut s2c = Vec::new();
        for _ in 0..32 {
            if !client.is_handshaking() && !server.is_handshaking() {
                break;
            }
            drain_tls_to_buf(&mut client, &mut c2s);
            if !c2s.is_empty() {
                feed_tls_from_buf(&mut server, &c2s);
                c2s.clear();
            }
            drain_tls_to_buf(&mut server, &mut s2c);
            if !s2c.is_empty() {
                feed_tls_from_buf(&mut client, &s2c);
                s2c.clear();
            }
        }
        assert!(!client.is_handshaking(), "client handshake did not finish");
        assert!(!server.is_handshaking(), "server handshake did not finish");

        assert_eq!(
            client.negotiated_key_exchange_group().unwrap().name(),
            rustls::NamedGroup::X25519MLKEM768
        );
        assert_eq!(
            server.negotiated_key_exchange_group().unwrap().name(),
            rustls::NamedGroup::X25519MLKEM768
        );
        assert_eq!(
            client.negotiated_cipher_suite().unwrap().suite(),
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
        );
        assert_eq!(
            server.negotiated_cipher_suite().unwrap().suite(),
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
        );
        assert!(tls_info().contains("X25519MLKEM768"));
    }

    fn provider_with_kx(
        kx_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> Arc<rustls::crypto::CryptoProvider> {
        Arc::new(rustls::crypto::CryptoProvider {
            kx_groups,
            ..rustls::crypto::aws_lc_rs::default_provider()
        })
    }

    fn pqc_only_kx() -> Vec<&'static dyn rustls::crypto::SupportedKxGroup> {
        vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768]
    }

    fn classical_only_kx() -> Vec<&'static dyn rustls::crypto::SupportedKxGroup> {
        use rustls::crypto::aws_lc_rs::kx_group;
        vec![kx_group::SECP384R1, kx_group::X25519, kx_group::SECP256R1]
    }

    fn make_server_with_provider(
        cert: CertificateDer<'static>,
        key_der: Vec<u8>,
        provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> ServerConfig {
        let key = PrivateKeyDer::Pkcs8(key_der.into());
        let tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap();
        let quic_crypto = QuicServerConfig::try_from(tls).unwrap();
        let mut cfg =
            ServerConfig::with_crypto(Arc::new(ObservingServerConfig(Arc::new(quic_crypto))));
        cfg.transport_config(high_throughput_transport());
        cfg
    }

    fn make_client_with_provider(
        cert: CertificateDer<'static>,
        provider: Arc<rustls::crypto::CryptoProvider>,
    ) -> ClientConfig {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let quic_crypto = QuicClientConfig::try_from(tls).unwrap();
        let mut cfg = ClientConfig::new(Arc::new(ObservingClientConfig(Arc::new(quic_crypto))));
        cfg.transport_config(high_throughput_transport());
        cfg
    }

    fn make_server_with_kx(
        cert: CertificateDer<'static>,
        key_der: Vec<u8>,
        kx_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> ServerConfig {
        make_server_with_provider(cert, key_der, provider_with_kx(kx_groups))
    }

    fn make_client_with_kx(
        cert: CertificateDer<'static>,
        kx_groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ) -> ClientConfig {
        make_client_with_provider(cert, provider_with_kx(kx_groups))
    }

    async fn assert_quic_round_trip_with_tls(
        srv_cfg: ServerConfig,
        cli_cfg: ClientConfig,
    ) -> (
        Option<NegotiatedTls>,
        Option<NegotiatedTls>,
        Option<OfferedTls>,
    ) {
        let server_ep = quinn::Endpoint::server(srv_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_addr = server_ep.local_addr().unwrap();
        let mut client_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client_ep.set_default_client_config(cli_cfg);

        let srv_task = tokio::spawn(async move {
            let conn = server_ep
                .accept()
                .await
                .unwrap()
                .accept()
                .unwrap()
                .await
                .unwrap();
            let srv_tls = negotiated_tls(&conn);
            if let Some(t) = srv_tls {
                assert_eq!(format_connection_tls_info(&conn), t.to_string());
            }
            let srv_offered = peer_offered_tls(&conn);
            if let Some(ref offered) = srv_offered {
                assert_eq!(
                    format_peer_offered_tls_info(&conn),
                    Some(offered.format_with_label("peer"))
                );
            }
            let (_, mut recv) = conn.accept_bi().await.unwrap();
            let env = read_msg(&mut recv).await.unwrap().unwrap();
            (env, srv_tls, srv_offered)
        });

        let conn = client_ep
            .connect(server_addr, "etr")
            .unwrap()
            .await
            .unwrap();
        let cli_tls = negotiated_tls(&conn);
        if let Some(t) = cli_tls {
            assert_eq!(format_connection_tls_info(&conn), t.to_string());
        }
        let (mut send, _) = conn.open_bi().await.unwrap();
        let env = Envelope {
            payload: Some(Payload::Heartbeat(Heartbeat::default())),
        };
        write_msg(&mut send, &env).await.unwrap();
        let (srv_env, srv_tls, srv_offered) = srv_task.await.unwrap();
        assert_eq!(srv_env, env);
        (cli_tls, srv_tls, srv_offered)
    }

    async fn assert_quic_round_trip(srv_cfg: ServerConfig, cli_cfg: ClientConfig) {
        let _ = assert_quic_round_trip_with_tls(srv_cfg, cli_cfg).await;
    }

    fn build_handshake_frame(msg_type: u8, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + body.len());
        out.push(msg_type);
        let len_bytes = (body.len() as u32).to_be_bytes();
        out.extend_from_slice(&len_bytes[1..4]);
        out.extend_from_slice(body);
        out
    }

    fn build_server_hello_msg(
        random: &[u8; 32],
        session_id: &[u8],
        cipher_suite: u16,
        compression: u8,
        extensions: &[(u16, Vec<u8>)],
    ) -> Vec<u8> {
        let mut ext_bytes = Vec::new();
        for (ext_type, ext_data) in extensions {
            ext_bytes.extend_from_slice(&ext_type.to_be_bytes());
            ext_bytes.extend_from_slice(&(ext_data.len() as u16).to_be_bytes());
            ext_bytes.extend_from_slice(ext_data);
        }

        let mut body = Vec::new();
        body.extend_from_slice(&0x0303u16.to_be_bytes());
        body.extend_from_slice(random);
        body.push(session_id.len() as u8);
        body.extend_from_slice(session_id);
        body.extend_from_slice(&cipher_suite.to_be_bytes());
        body.push(compression);
        body.extend_from_slice(&(ext_bytes.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext_bytes);
        build_handshake_frame(HANDSHAKE_TYPE_SERVER_HELLO, &body)
    }

    fn build_client_hello_msg(
        session_id: &[u8],
        cipher_suites: &[u16],
        supported_groups: Option<&[u16]>,
    ) -> Vec<u8> {
        let mut ext_bytes = Vec::new();
        if let Some(groups) = supported_groups {
            let mut sg_data = Vec::with_capacity(2 + groups.len() * 2);
            sg_data.extend_from_slice(&((groups.len() * 2) as u16).to_be_bytes());
            for g in groups {
                sg_data.extend_from_slice(&g.to_be_bytes());
            }
            ext_bytes.extend_from_slice(&EXT_SUPPORTED_GROUPS.to_be_bytes());
            ext_bytes.extend_from_slice(&(sg_data.len() as u16).to_be_bytes());
            ext_bytes.extend_from_slice(&sg_data);
        }

        let mut body = Vec::new();
        body.extend_from_slice(&0x0303u16.to_be_bytes());
        body.extend_from_slice(&[0xAA; 32]);
        body.push(session_id.len() as u8);
        body.extend_from_slice(session_id);
        body.extend_from_slice(&((cipher_suites.len() * 2) as u16).to_be_bytes());
        for cs in cipher_suites {
            body.extend_from_slice(&cs.to_be_bytes());
        }
        body.push(1); // compression_methods len
        body.push(0); // null compression
        body.extend_from_slice(&(ext_bytes.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext_bytes);
        build_handshake_frame(HANDSHAKE_TYPE_CLIENT_HELLO, &body)
    }

    fn key_share_server_ext(group: u16, share_len: usize) -> (u16, Vec<u8>) {
        let mut data = Vec::with_capacity(4 + share_len);
        data.extend_from_slice(&group.to_be_bytes());
        data.extend_from_slice(&(share_len as u16).to_be_bytes());
        data.resize(4 + share_len, 0xAB);
        (EXT_KEY_SHARE, data)
    }

    #[test]
    fn test_local_offered_tls_matches_provider() {
        let offered = local_offered_tls();
        assert_eq!(
            offered.key_exchange_groups.first().copied(),
            Some(rustls::NamedGroup::X25519MLKEM768)
        );
        assert!(
            offered
                .cipher_suites
                .contains(&rustls::CipherSuite::TLS13_AES_256_GCM_SHA384)
        );
        let formatted = format_local_offered_tls_info();
        assert!(formatted.starts_with("TLS 1.3/QUIC offered (local): kx=X25519MLKEM768"));
        assert!(formatted.contains("TLS_AES_256_GCM_SHA384"));
    }

    #[test]
    fn test_client_hello_parser_single_and_fragmented() {
        let msg = build_client_hello_msg(
            &[0x12; 32],
            &[
                TLS_EMPTY_RENEGOTIATION_INFO_SCSV,
                u16::from(rustls::CipherSuite::TLS13_AES_256_GCM_SHA384),
                u16::from(rustls::CipherSuite::TLS13_AES_128_GCM_SHA256),
                u16::from(rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256),
            ],
            Some(&[
                u16::from(rustls::NamedGroup::X25519MLKEM768),
                u16::from(rustls::NamedGroup::X25519),
            ]),
        );
        let expected = OfferedTls {
            key_exchange_groups: vec![
                rustls::NamedGroup::X25519MLKEM768,
                rustls::NamedGroup::X25519,
            ],
            cipher_suites: vec![
                rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
                rustls::CipherSuite::TLS13_AES_128_GCM_SHA256,
                rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            ],
        };

        for chunk_size in [msg.len(), 1, 19] {
            let mut obs = ClientHelloObserver::default();
            for chunk in msg.chunks(chunk_size) {
                obs.observe(chunk);
            }
            assert_eq!(obs.offered, Some(expected.clone()));
            assert!(obs.frame.done);
            assert_eq!(obs.frame.buf.capacity(), 0);
        }

        // Wrong handshake type, malformed length, and oversized chunk stop safely.
        let mut obs_bad_type = ClientHelloObserver::default();
        obs_bad_type.observe(&build_handshake_frame(
            HANDSHAKE_TYPE_SERVER_HELLO,
            &[0u8; 40],
        ));
        assert_eq!(obs_bad_type.offered, None);
        assert!(obs_bad_type.frame.done);

        let mut obs_big = ClientHelloObserver::default();
        obs_big.observe(&vec![
            HANDSHAKE_TYPE_CLIENT_HELLO;
            MAX_HANDSHAKE_OBS_BUF + 1
        ]);
        assert_eq!(obs_big.offered, None);
        assert!(obs_big.frame.done);
        assert_eq!(obs_big.frame.buf.capacity(), 0);
    }

    #[test]
    fn test_server_hello_parser_single_and_fragmented() {
        let msg = build_server_hello_msg(
            &[0x11; 32],
            &[0x22; 32],
            u16::from(rustls::CipherSuite::TLS13_AES_256_GCM_SHA384),
            0,
            &[
                (0x002b, vec![0x03, 0x04]), // supported_versions = TLS 1.3
                key_share_server_ext(u16::from(rustls::NamedGroup::X25519MLKEM768), 1088),
            ],
        );
        let expected = NegotiatedTls {
            key_exchange: rustls::NamedGroup::X25519MLKEM768,
            cipher_suite: rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            hello_retry_group: None,
        };

        for chunk_size in [msg.len(), 1, 17] {
            let mut obs = ServerHelloObserver::default();
            for chunk in msg.chunks(chunk_size) {
                obs.observe(chunk);
            }
            assert_eq!(obs.negotiated, Some(expected));
            assert!(obs.frame.done);
            assert!(obs.frame.buf.is_empty());
            assert_eq!(obs.frame.buf.capacity(), 0);
        }
    }

    #[test]
    fn test_server_hello_parser_skips_hello_retry_request() {
        let hrr = build_server_hello_msg(
            &HELLO_RETRY_REQUEST_RANDOM,
            &[0x33; 32],
            u16::from(rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256),
            0,
            &[(
                EXT_KEY_SHARE,
                u16::from(rustls::NamedGroup::secp384r1)
                    .to_be_bytes()
                    .to_vec(),
            )],
        );
        let real_sh = build_server_hello_msg(
            &[0x44; 32],
            &[0x33; 32],
            u16::from(rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256),
            0,
            &[key_share_server_ext(
                u16::from(rustls::NamedGroup::secp384r1),
                97,
            )],
        );
        let mut stream = Vec::with_capacity(hrr.len() + real_sh.len());
        stream.extend_from_slice(&hrr);
        stream.extend_from_slice(&real_sh);

        let expected = NegotiatedTls {
            key_exchange: rustls::NamedGroup::secp384r1,
            cipher_suite: rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            hello_retry_group: Some(rustls::NamedGroup::secp384r1),
        };

        // HRR alone must leave the observer open with no latched result.
        let mut obs_split = ServerHelloObserver::default();
        obs_split.observe(&hrr);
        assert_eq!(obs_split.negotiated, None);
        assert!(!obs_split.frame.done);
        obs_split.observe(&real_sh);
        assert_eq!(obs_split.negotiated, Some(expected));
        assert!(obs_split.frame.done);

        // Contiguous and fragmented delivery across HRR + ServerHello.
        for chunk_size in [stream.len(), 13] {
            let mut obs = ServerHelloObserver::default();
            for chunk in stream.chunks(chunk_size) {
                obs.observe(chunk);
            }
            assert_eq!(obs.negotiated, Some(expected));
            assert!(obs.frame.done);
            assert_eq!(obs.frame.buf.capacity(), 0);
        }
    }

    #[test]
    fn test_server_hello_parser_malformed_and_oversized() {
        // Non-ServerHello handshake message stops cleanly.
        let mut obs = ServerHelloObserver::default();
        obs.observe(&build_handshake_frame(0x01, &[0u8; 40]));
        assert_eq!(obs.negotiated, None);
        assert!(obs.frame.done);
        assert_eq!(obs.frame.buf.capacity(), 0);

        // Malformed bodies: missing key_share, empty share, bad compression, oversized sid_len.
        let bad_cases = vec![
            build_server_hello_msg(&[0x55; 32], &[], 0x1302, 0, &[]),
            build_server_hello_msg(
                &[0x55; 32],
                &[],
                0x1302,
                0,
                &[key_share_server_ext(0x001d, 0)],
            ),
            build_server_hello_msg(
                &[0x55; 32],
                &[],
                0x1302,
                1,
                &[key_share_server_ext(0x001d, 32)],
            ),
            build_handshake_frame(HANDSHAKE_TYPE_SERVER_HELLO, &[0x03, 0x03]),
        ];
        for frame in bad_cases {
            let mut obs = ServerHelloObserver::default();
            obs.observe(&frame);
            assert_eq!(obs.negotiated, None);
            assert!(obs.frame.done);
            assert_eq!(obs.frame.buf.capacity(), 0);
        }

        // Declared handshake length exceeding MAX_HANDSHAKE_OBS_BUF stops without allocating.
        let mut obs_hdr = ServerHelloObserver::default();
        obs_hdr.observe(&[HANDSHAKE_TYPE_SERVER_HELLO, 0x01, 0x00, 0x00]);
        assert_eq!(obs_hdr.negotiated, None);
        assert!(obs_hdr.frame.done);
        assert_eq!(obs_hdr.frame.buf.capacity(), 0);

        // Single chunk exceeding MAX_HANDSHAKE_OBS_BUF stops cleanly.
        let mut obs_big = ServerHelloObserver::default();
        obs_big.observe(&vec![
            HANDSHAKE_TYPE_SERVER_HELLO;
            MAX_HANDSHAKE_OBS_BUF + 1
        ]);
        assert_eq!(obs_big.negotiated, None);
        assert!(obs_big.frame.done);
        assert_eq!(obs_big.frame.buf.capacity(), 0);
    }

    #[tokio::test]
    async fn test_quic_reports_negotiated_pqc_tls_on_both_sides() {
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = server_config(cert.clone(), key).unwrap();
        let cli_cfg = client_config(cert).unwrap();

        let (cli_tls, srv_tls, peer_offered) =
            assert_quic_round_trip_with_tls(srv_cfg, cli_cfg).await;
        let expected = NegotiatedTls {
            key_exchange: rustls::NamedGroup::X25519MLKEM768,
            cipher_suite: rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            hello_retry_group: None,
        };
        assert_eq!(cli_tls, Some(expected));
        assert_eq!(srv_tls, Some(expected));
        assert_eq!(
            expected.to_string(),
            "TLS 1.3/QUIC negotiated: kx=X25519MLKEM768 cipher=TLS_AES_256_GCM_SHA384 (cert-pinned)"
        );
        let offered = peer_offered.expect("server must capture ClientHello offered algorithms");
        assert!(
            offered
                .key_exchange_groups
                .contains(&rustls::NamedGroup::X25519MLKEM768)
        );
        assert!(
            offered
                .cipher_suites
                .contains(&rustls::CipherSuite::TLS13_AES_256_GCM_SHA384)
        );
        assert!(
            offered
                .cipher_suites
                .contains(&rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256)
        );
    }

    #[tokio::test]
    async fn test_quic_reports_negotiated_classical_fallback_after_hrr() {
        // Default client (rustls 0.23.49 sends X25519MLKEM768 + secp384r1 shares via
        // PostQuantumAndClassical) -> classical server preferring secp384r1 negotiates in 1-RTT.
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = make_server_with_kx(cert.clone(), key, classical_only_kx());
        let cli_cfg = client_config(cert).unwrap();
        let (cli_tls, srv_tls, peer_offered) =
            assert_quic_round_trip_with_tls(srv_cfg, cli_cfg).await;
        let expected_direct_p384 = NegotiatedTls {
            key_exchange: rustls::NamedGroup::secp384r1,
            cipher_suite: rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            hello_retry_group: None,
        };
        assert_eq!(cli_tls, Some(expected_direct_p384));
        assert_eq!(srv_tls, Some(expected_direct_p384));
        assert_eq!(
            expected_direct_p384.to_string(),
            "TLS 1.3/QUIC negotiated: kx=secp384r1 cipher=TLS_AES_256_GCM_SHA384 (cert-pinned)"
        );
        assert!(
            peer_offered
                .unwrap()
                .key_exchange_groups
                .contains(&rustls::NamedGroup::X25519MLKEM768)
        );

        // Default client (initial shares: X25519MLKEM768, secp384r1) -> X25519-only server
        // forces a real HelloRetryRequest for X25519.
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = make_server_with_kx(
            cert.clone(),
            key,
            vec![rustls::crypto::aws_lc_rs::kx_group::X25519],
        );
        let cli_cfg = client_config(cert).unwrap();
        let (cli_tls, srv_tls, peer_offered) =
            assert_quic_round_trip_with_tls(srv_cfg, cli_cfg).await;
        let expected_after_hrr = NegotiatedTls {
            key_exchange: rustls::NamedGroup::X25519,
            cipher_suite: rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            hello_retry_group: Some(rustls::NamedGroup::X25519),
        };
        assert_eq!(cli_tls, Some(expected_after_hrr));
        assert_eq!(srv_tls, Some(expected_after_hrr));
        assert_eq!(
            expected_after_hrr.to_string(),
            "TLS 1.3/QUIC negotiated: kx=X25519 cipher=TLS_AES_256_GCM_SHA384 (cert-pinned, after HelloRetryRequest)"
        );
        // Server's ClientHelloObserver must retain the original initial ClientHello proposal (including PQC).
        assert!(
            peer_offered
                .unwrap()
                .key_exchange_groups
                .contains(&rustls::NamedGroup::X25519MLKEM768)
        );

        // Older classical client -> new server (server supports secp384r1 directly; no HRR).
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = server_config(cert.clone(), key).unwrap();
        let cli_cfg = make_client_with_kx(cert, classical_only_kx());
        let (cli_tls, srv_tls, peer_offered) =
            assert_quic_round_trip_with_tls(srv_cfg, cli_cfg).await;
        let expected_direct = NegotiatedTls {
            key_exchange: rustls::NamedGroup::secp384r1,
            cipher_suite: rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            hello_retry_group: None,
        };
        assert_eq!(cli_tls, Some(expected_direct));
        assert_eq!(srv_tls, Some(expected_direct));
        assert!(
            !peer_offered
                .unwrap()
                .key_exchange_groups
                .contains(&rustls::NamedGroup::X25519MLKEM768)
        );
    }

    #[tokio::test]
    async fn test_quic_reports_negotiated_chacha20_cipher_suite() {
        use rustls::crypto::aws_lc_rs::{cipher_suite, kx_group};
        let provider = Arc::new(rustls::crypto::CryptoProvider {
            // Retain TLS13_AES_128_GCM_SHA256 because QuicServerConfig requires the QUIC initial suite.
            cipher_suites: vec![
                cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
                cipher_suite::TLS13_AES_128_GCM_SHA256,
            ],
            kx_groups: vec![kx_group::X25519],
            ..rustls::crypto::aws_lc_rs::default_provider()
        });

        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = make_server_with_provider(cert.clone(), key, Arc::clone(&provider));
        let cli_cfg = make_client_with_provider(cert, provider);
        let (cli_tls, srv_tls, _) = assert_quic_round_trip_with_tls(srv_cfg, cli_cfg).await;
        let expected = NegotiatedTls {
            key_exchange: rustls::NamedGroup::X25519,
            cipher_suite: rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            hello_retry_group: None,
        };
        assert_eq!(cli_tls, Some(expected));
        assert_eq!(srv_tls, Some(expected));
        assert_eq!(
            expected.to_string(),
            "TLS 1.3/QUIC negotiated: kx=X25519 cipher=TLS_CHACHA20_POLY1305_SHA256 (cert-pinned)"
        );
    }

    #[tokio::test]
    async fn test_quic_client_negotiates_pqc_only_server() {
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = make_server_with_kx(cert.clone(), key, pqc_only_kx());
        let cli_cfg = client_config(cert).unwrap();
        assert_quic_round_trip(srv_cfg, cli_cfg).await;
    }

    #[tokio::test]
    async fn test_quic_server_negotiates_pqc_only_client() {
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = server_config(cert.clone(), key).unwrap();
        let cli_cfg = make_client_with_kx(cert, pqc_only_kx());
        assert_quic_round_trip(srv_cfg, cli_cfg).await;
    }

    #[tokio::test]
    async fn test_quic_pqc_only_server_rejects_classical_client() {
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = make_server_with_kx(cert.clone(), key, pqc_only_kx());
        let cli_cfg = make_client_with_kx(cert, classical_only_kx());

        let server_ep = quinn::Endpoint::server(srv_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let server_addr = server_ep.local_addr().unwrap();
        let mut client_ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        client_ep.set_default_client_config(cli_cfg);

        let srv_task = tokio::spawn(async move {
            tokio::time::timeout(std::time::Duration::from_secs(5), async move {
                let incoming = server_ep.accept().await.unwrap();
                incoming.accept()?.await
            })
            .await
            .expect("server handshake timed out")
        });

        let cli_res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client_ep.connect(server_addr, "etr").unwrap(),
        )
        .await
        .expect("client handshake timed out");

        assert!(
            cli_res.is_err(),
            "classical-only client must fail against PQC-only server"
        );
        assert!(
            srv_task.await.unwrap().is_err(),
            "PQC-only server must reject classical-only client"
        );
    }

    #[tokio::test]
    async fn test_quic_backward_compat_classical_fallback() {
        // New client -> older classical-only server.
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = make_server_with_kx(cert.clone(), key, classical_only_kx());
        let cli_cfg = client_config(cert).unwrap();
        assert_quic_round_trip(srv_cfg, cli_cfg).await;

        // Older classical-only client -> new server.
        let (cert, key) = generate_self_signed_cert();
        let srv_cfg = server_config(cert.clone(), key).unwrap();
        let cli_cfg = make_client_with_kx(cert, classical_only_kx());
        assert_quic_round_trip(srv_cfg, cli_cfg).await;
    }

    #[tokio::test]
    async fn test_quic_pqc_handshake_worst_case_mtu() {
        // Test default initial MTU (1200, multi-packet ClientHello Initial) and 1274 worst-case header.
        for min_mtu in [None, Some(1274)] {
            let (cert, key) = generate_self_signed_cert();
            let mut srv_cfg = server_config(cert.clone(), key).unwrap();
            let mut cli_cfg = client_config(cert).unwrap();
            if let Some(mtu) = min_mtu {
                Arc::get_mut(&mut srv_cfg.transport).unwrap().min_mtu(mtu);
                let mut cli_transport = quinn::TransportConfig::default();
                cli_transport.min_mtu(mtu);
                cli_cfg.transport_config(Arc::new(cli_transport));
            }
            assert_quic_round_trip(srv_cfg, cli_cfg).await;
        }
    }
}

#[cfg(test)]
mod transport_bounds_tests {
    use super::*;

    /// The window is only this large because the dependency floor guarantees a quinn-proto that
    /// coalesces contiguous chunks. This asserts the two stay coupled in the *documentation*
    /// sense; the enforcement lives in `Cargo.toml`, not here.
    ///
    /// **Why the enforcement is not a test, which is the interesting part.** Two attempts were
    /// made and both were unfit:
    ///
    /// 1. *Read the pinned quinn-proto version from `Cargo.lock`.* It could never fail —
    ///    `cargo test` re-resolves and rewrites the lockfile before the test runs, so a
    ///    downgrade was silently undone and the guard always saw a fixed version.
    /// 2. *Reproduce the teardown behaviourally* — stall the reader, fill the window, assert the
    ///    connection survives. It **passed on the vulnerable quinn-proto 0.11.15 as well**, so it
    ///    discriminated nothing. The real failure needs the receive path to batch datagrams (GRO)
    ///    so that frames are small slices of large allocations, which is what drives quinn's
    ///    `over_allocation` past its threshold. An in-process loopback test at modest rate never
    ///    gets there.
    ///
    /// So the floor is expressed as `quinn = "0.11.12"` in `Cargo.toml`, where cargo enforces it
    /// at resolution time and cannot select a vulnerable pair at all. Verified: `cargo update -p
    /// quinn --precise 0.11.11` is refused. The behavioural coverage that *does* discriminate is
    /// `just stress-local`, which died 5/5 on the old pair and passes on this one.
    #[test]
    fn window_and_chunk_cap_relationship_is_documented() {
        let worst_case_chunks = STREAM_RECEIVE_WINDOW / MIN_EXPECTED_FRAME_PAYLOAD;
        assert!(
            worst_case_chunks > QUINN_ASSEMBLER_CHUNK_CAP,
            "STREAM_RECEIVE_WINDOW now allows only {worst_case_chunks} chunks, which is safe on \
             ANY quinn-proto. That is fine, but high_throughput_transport's comment and the \
             Cargo.toml floor both claim the size depends on quinn-proto >= {}.{}.{} — update \
             them rather than leaving a rationale that no longer applies.",
            QUINN_PROTO_FIXED.0,
            QUINN_PROTO_FIXED.1,
            QUINN_PROTO_FIXED.2,
        );
    }
}
