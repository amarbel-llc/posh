//! Local TCP port forwarding (FDR 0023) over RFC 0017 `forward` channels.
//!
//! Four layers, top to bottom of this file:
//!
//!   * [`ForwardSpec`]: the `-L [bind_address:]port:host:hostport` grammar
//!     and its encoding on the mux IPC socket.
//!   * [`ForwardPayload`]: the RFC 0017 §2 instruction payload.
//!   * [`ForwardMux`]: the stream engine. Wire-only and clock-free (`now` is
//!     passed in), so reliability, the window, half-close and the congestion
//!     response are unit-tested in virtual time without a socket.
//!   * [`ForwardPump`], [`ForwardConnector`], [`bind_all`]: the TCP sockets
//!     on either end, spliced into the mux daemon's and the remote peer's
//!     poll loops. This module owns no event loop.
//!
//! The `agent` kind's engine (`agent::AgentChannelMux`) is deliberately NOT
//! reused or reshaped: see FDR 0023 "A sibling channel kind".

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, RawFd};

use crate::remote::channel::{ChannelAllocator, ChannelId, Role, KIND_FORWARD};
use crate::remote::sync::InputOutbox;
use crate::util::{self, Error, Result};

// ---------------------------------------------------------------------------
// The -L grammar.

/// One `-L` forward, normalised: where to listen on this machine and what the
/// remote host connects to. Hosts are stored WITHOUT brackets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardSpec {
    pub bind_host: String,
    pub bind_port: u16,
    pub host: String,
    pub port: u16,
}

/// `host:port`, with an IPv6 literal bracketed.
fn host_port_label(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

impl ForwardSpec {
    /// Parses OpenSSH's `[bind_address:]port:host:hostport`. `host` and
    /// `bind_address` may be a name, an IPv4 literal or a bracketed IPv6
    /// literal. No `bind_address` (or `localhost`) is `127.0.0.1`; an empty
    /// one or `*` is every address.
    pub fn parse(s: &str) -> Result<ForwardSpec> {
        let bad = |why: &str| {
            Error::Msg(format!(
                "invalid -L value {s:?} ({why}); expected [bind_address:]port:host:hostport"
            ))
        };
        let fields = split_fields(s).ok_or_else(|| bad("unbalanced brackets"))?;
        let (bind, rest) = match fields.len() {
            3 => (None, &fields[..]),
            4 => (Some(fields[0].as_str()), &fields[1..]),
            _ => return Err(bad("wrong number of fields; bracket an IPv6 address")),
        };
        let port_of = |v: &str, what: &str| -> Result<u16> {
            match v.parse::<u16>() {
                Ok(p) if p != 0 => Ok(p),
                _ => Err(bad(&format!("{what} {v:?} is not a port number"))),
            }
        };
        let bind_port = port_of(&rest[0], "the listening port")?;
        let host = rest[1].clone();
        let port = port_of(&rest[2], "the target port")?;
        let name_ok = |h: &str| {
            !h.is_empty() && h.len() <= 255 && !h.chars().any(|c| c.is_control() || c.is_whitespace())
        };
        if !name_ok(&host) {
            return Err(bad("the target host is empty or not a host name"));
        }
        let bind_host = match bind {
            None | Some("localhost") => "127.0.0.1".to_string(),
            Some("" | "*") => "0.0.0.0".to_string(),
            Some(b) if name_ok(b) => b.to_string(),
            Some(_) => return Err(bad("the bind address is not a host name")),
        };
        Ok(ForwardSpec {
            bind_host,
            bind_port,
            host,
            port,
        })
    }

    /// The listening address as the user reads it (`127.0.0.1:5173`).
    pub fn bind_label(&self) -> String {
        host_port_label(&self.bind_host, self.bind_port)
    }

    /// The target as the user reads it (`127.0.0.1:5173`).
    pub fn target_label(&self) -> String {
        host_port_label(&self.host, self.port)
    }
}

/// Splits on `:` outside brackets, dropping the brackets of a bracketed
/// field. `None` on an unbalanced or misplaced bracket.
fn split_fields(s: &str) -> Option<Vec<String>> {
    let mut fields = Vec::new();
    let mut rest = s;
    loop {
        if let Some(inner) = rest.strip_prefix('[') {
            let close = inner.find(']')?;
            fields.push(inner[..close].to_string());
            match &inner[close + 1..] {
                "" => return Some(fields),
                after => rest = after.strip_prefix(':')?,
            }
        } else {
            match rest.split_once(':') {
                Some((field, after)) => {
                    if field.contains(['[', ']']) {
                        return None;
                    }
                    fields.push(field.to_string());
                    rest = after;
                }
                None => {
                    if rest.contains(['[', ']']) {
                        return None;
                    }
                    fields.push(rest.to_string());
                    return Some(fields);
                }
            }
        }
    }
}

/// The mux IPC `ForwardAdd` body: one spec per line, tab-separated. Hosts
/// carry no whitespace or control bytes ([`ForwardSpec::parse`]).
pub fn encode_specs(specs: &[ForwardSpec]) -> Vec<u8> {
    let mut out = String::new();
    for s in specs {
        out.push_str(&format!("{}\t{}\t{}\t{}\n", s.bind_host, s.bind_port, s.host, s.port));
    }
    out.into_bytes()
}

/// Inverse of [`encode_specs`]. `None` on anything malformed or empty.
pub fn decode_specs(payload: &[u8]) -> Option<Vec<ForwardSpec>> {
    let text = std::str::from_utf8(payload).ok()?;
    let mut specs = Vec::new();
    for line in text.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let [bind_host, bind_port, host, port] = f[..] else {
            return None;
        };
        specs.push(ForwardSpec {
            bind_host: bind_host.to_string(),
            bind_port: bind_port.parse().ok().filter(|p| *p != 0)?,
            host: host.to_string(),
            port: port.parse().ok().filter(|p| *p != 0)?,
        });
    }
    (!specs.is_empty()).then_some(specs)
}

// ---------------------------------------------------------------------------
// RFC 0017 §2: the payload.

pub const FWD_FLAG_OPEN: u8 = 0x01;
pub const FWD_FLAG_CLOSE: u8 = 0x02;
pub const FWD_FLAG_FAIL: u8 = 0x04;
pub const FWD_FLAG_EOF: u8 = 0x08;
pub const FWD_FLAG_PING: u8 = 0x10;
const FWD_FLAGS_KNOWN: u8 =
    FWD_FLAG_OPEN | FWD_FLAG_CLOSE | FWD_FLAG_FAIL | FWD_FLAG_EOF | FWD_FLAG_PING;
/// flags u8 + send_base u64 LE + recv_ack u64 LE + window u32 LE.
pub const FWD_HEADER_LEN: usize = 21;
/// §2: a FAIL's reason is at most this many bytes.
const FAIL_REASON_MAX: usize = 255;

/// One `forward` channel instruction (RFC 0017 §2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardPayload {
    pub flags: u8,
    pub send_base: u64,
    pub recv_ack: u64,
    pub window: u32,
    /// §3 open body `(host, port)`: present iff `FWD_FLAG_OPEN` is set.
    pub open: Option<(String, u16)>,
    pub data: Vec<u8>,
}

/// Why a payload did not decode. A bad open body is told apart because the
/// server answers it with FAIL rather than silence (§3).
#[derive(Debug, PartialEq, Eq)]
pub enum PayloadError {
    Truncated,
    BadOpen,
}

impl ForwardPayload {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(FWD_HEADER_LEN + 3 + self.data.len());
        out.push(self.flags);
        out.extend_from_slice(&self.send_base.to_le_bytes());
        out.extend_from_slice(&self.recv_ack.to_le_bytes());
        out.extend_from_slice(&self.window.to_le_bytes());
        if let Some((host, port)) = &self.open {
            out.extend_from_slice(&port.to_le_bytes());
            out.push(host.len().min(255) as u8);
            out.extend_from_slice(&host.as_bytes()[..host.len().min(255)]);
        }
        out.extend_from_slice(&self.data);
        out
    }

    pub fn decode(input: &[u8]) -> std::result::Result<ForwardPayload, PayloadError> {
        if input.len() < FWD_HEADER_LEN {
            return Err(PayloadError::Truncated);
        }
        let flags = input[0];
        let mut rest = &input[FWD_HEADER_LEN..];
        let open = if flags & FWD_FLAG_OPEN != 0 {
            if rest.len() < 3 {
                return Err(PayloadError::BadOpen);
            }
            let port = u16::from_le_bytes([rest[0], rest[1]]);
            let len = rest[2] as usize;
            let host = rest.get(3..3 + len).ok_or(PayloadError::BadOpen)?;
            let host = std::str::from_utf8(host).map_err(|_| PayloadError::BadOpen)?;
            if port == 0 || host.is_empty() {
                return Err(PayloadError::BadOpen);
            }
            rest = &rest[3 + len..];
            Some((host.to_string(), port))
        } else {
            None
        };
        Ok(ForwardPayload {
            flags,
            send_base: u64::from_le_bytes(input[1..9].try_into().unwrap()),
            recv_ack: u64::from_le_bytes(input[9..17].try_into().unwrap()),
            window: u32::from_le_bytes(input[17..21].try_into().unwrap()),
            open,
            data: rest.to_vec(),
        })
    }
}

// ---------------------------------------------------------------------------
// The stream engine. Tuning levers: FDR 0023 "Tuning Levers".

/// §4.1: data bytes per instruction. An instruction is lost whole when any
/// of its datagrams is, so it is kept to a handful of fragments.
pub const FWD_DATA_MAX: usize = 8 * 1024;
/// §6: bytes buffered per channel, each way — the unacknowledged outbound
/// stream, and inbound bytes accepted but not yet written to the socket.
/// The second is what the advertised window is measured against.
pub const FWD_BUF_MAX: usize = 256 * 1024;
/// §6: concurrent `forward` channels per connection.
pub const MAX_FORWARD_CHANNELS: usize = 64;
/// §4.2: the window a sender assumes before the peer's first instruction —
/// enough for a request to ride with the OPEN.
const INITIAL_PEER_WINDOW: u32 = 16 * 1024;
/// §4.4 (RFC 0011 §9.2): the bound on unacknowledged bytes in flight across
/// every `forward` channel of the connection.
const CWND_INIT: usize = 64 * 1024;
const CWND_FLOOR: usize = FWD_DATA_MAX;
const CWND_MAX: usize = 1024 * 1024;
/// RFC 0011 §4.1: `forward` data emitted per [`ForwardMux::outgoing`] call,
/// so a session instruction never waits behind more than this.
const DRAIN_MAX: usize = 128 * 1024;
/// RFC 0011 §9.2: the retransmission interval doubles per unanswered
/// timeout, at most this many times.
const BACKOFF_SHIFT_MAX: u32 = 3;
/// How often a terminal (CLOSE/FAIL) is sent, on the backed-off cadence,
/// before the channel retires unanswered. A peer that still has the channel
/// answers the first one it receives with its own CLOSE, which retires us at
/// once; the quota only bounds the wait for a peer that never does (it never
/// saw the OPEN, or is gone). Sized to outlast an outage of over a minute at
/// the 1 s RTO clamp, so an idle far half is not orphaned by a roam.
const TERM_RETRANSMITS: u32 = 12;
/// RFC 0011 §3.3 closed-identifier memory.
const CLOSED_CHANNEL_MEMORY: usize = 256;
/// Pure acknowledgements that repeat the same offset before the sender
/// resumes from it without waiting for the timer.
const DUP_ACK_THRESHOLD: u32 = 3;

/// What an inbound instruction asks the socket layer to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FwdEvent {
    /// Server end: the client opened a channel to `host:port`.
    Opened {
        id: ChannelId,
        host: String,
        port: u16,
    },
    /// The peer's stream ended (§4.3). The socket's sending half is shut
    /// down once the bytes already accepted have been written.
    PeerEof { id: ChannelId },
    /// The peer ended the channel abnormally: CLOSE (`reason` is `None`) or
    /// FAIL with the far end's reason. The channel is already gone.
    Closed {
        id: ChannelId,
        reason: Option<String>,
    },
}

struct Chan {
    id: ChannelId,
    /// The §3 open body, kept by the opener while it repeats OPEN.
    target: Option<(String, u16)>,
    open_unconfirmed: bool,
    // -- outbound stream --
    out: InputOutbox,
    /// Next offset to transmit; `out.base() <= next_send <= out.end_offset()`.
    next_send: u64,
    local_eof: bool,
    /// The EOF went out on an instruction since the last resume-from-base.
    eof_sent: bool,
    eof_acked: bool,
    peer_ack: u64,
    peer_window: u32,
    // -- inbound stream --
    rx_next: u64,
    rx: VecDeque<u8>,
    peer_eof: bool,
    /// The window carried by our last instruction (§4.2 reopen rule).
    adv_window: u32,
    // -- control --
    /// A terminal we owe the peer: the flag and, for FAIL, its reason.
    term: Option<(u8, Vec<u8>)>,
    term_sends: u32,
    /// The peer retired the channel after an orderly close (§5).
    peer_closed: bool,
    /// One instruction is owed now: an acknowledgement, a window update, the
    /// OPEN, an EOF, a PING answer or a terminal.
    send_due: bool,
    /// The next instruction carries PING (the §4.2 window probe).
    ping_out: bool,
    /// Start of the running retransmission timer.
    timer: Option<u64>,
    retx_streak: u32,
    dup_acks: u32,
}

impl Chan {
    fn new(id: ChannelId, target: Option<(String, u16)>) -> Chan {
        Chan {
            id,
            open_unconfirmed: target.is_some(),
            target,
            out: InputOutbox::new(),
            next_send: 0,
            local_eof: false,
            eof_sent: false,
            eof_acked: false,
            peer_ack: 0,
            peer_window: INITIAL_PEER_WINDOW,
            rx_next: 0,
            rx: VecDeque::new(),
            peer_eof: false,
            adv_window: FWD_BUF_MAX as u32,
            term: None,
            term_sends: 0,
            peer_closed: false,
            send_due: true,
            ping_out: false,
            timer: None,
            retx_streak: 0,
            dup_acks: 0,
        }
    }

    fn inflight(&self) -> usize {
        (self.next_send - self.out.base()) as usize
    }

    fn window(&self) -> u32 {
        (FWD_BUF_MAX - self.rx.len().min(FWD_BUF_MAX)) as u32
    }

    fn recv_ack(&self) -> u64 {
        self.rx_next + u64::from(self.peer_eof)
    }

    fn window_limit(&self) -> u64 {
        self.peer_ack.saturating_add(u64::from(self.peer_window))
    }

    /// §4.2: data is pending, none of it is in flight, and the peer's window
    /// admits none of it.
    fn window_blocked(&self) -> bool {
        self.next_send == self.out.base()
            && self.next_send < self.out.end_offset()
            && self.window_limit() <= self.next_send
    }

    /// Something of ours is out and unanswered, so the retransmission timer
    /// must run: data, an EOF, the OPEN, or a closed window we must probe.
    fn wants_timer(&self) -> bool {
        self.inflight() > 0
            || (self.eof_sent && !self.eof_acked)
            || self.open_unconfirmed
            || self.window_blocked()
    }

    /// §5: both streams ended and were acknowledged, and nothing is owed.
    fn done(&self) -> bool {
        self.term.is_none()
            && self.local_eof
            && self.eof_acked
            && self.peer_eof
            && (self.peer_closed || !self.send_due)
    }
}

struct Tombstone {
    id: ChannelId,
    flag: u8,
    reason: Vec<u8>,
    echo_due: bool,
    final_base: u64,
    final_ack: u64,
}

/// Counters for the status lines (FDR 0023 "Observability").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ForwardStats {
    pub channels: usize,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub retx_bytes: u64,
    pub cwnd: usize,
    pub cuts: u64,
}

/// The RFC 0017 stream engine for one connection: every `forward` channel's
/// two cumulative streams, their windows, and the shared in-flight bound.
pub struct ForwardMux {
    role: Role,
    alloc: ChannelAllocator,
    /// Server end: whether OPENs are served at all (§6).
    enabled: bool,
    chans: Vec<Chan>,
    closed: Vec<Tombstone>,
    cwnd: usize,
    last_cut: Option<u64>,
    /// The last drain stopped at [`DRAIN_MAX`] with data still sendable.
    drain_capped: bool,
    congestion: bool,
    stats: ForwardStats,
}

impl ForwardMux {
    /// The opener end (RFC 0017 §1: the client opens `forward` channels).
    pub fn new_client() -> ForwardMux {
        ForwardMux::new(Role::Client, true)
    }

    /// The adopter end. `enabled = false` is the remote host's refusal
    /// (`POSH_TCP_FORWARD=0`): every OPEN is answered FAIL.
    pub fn new_server(enabled: bool) -> ForwardMux {
        ForwardMux::new(Role::Server, enabled)
    }

    fn new(role: Role, enabled: bool) -> ForwardMux {
        ForwardMux {
            role,
            alloc: ChannelAllocator::new(role),
            enabled,
            chans: Vec::new(),
            closed: Vec::new(),
            cwnd: CWND_INIT,
            last_cut: None,
            drain_capped: false,
            congestion: crate::remote::agent::congestion_selected(),
            stats: ForwardStats::default(),
        }
    }

    // -- the socket layer's view of one channel --

    /// Client end: opens a channel to `host:port`. `None` at the §6 bound.
    pub fn open(&mut self, host: &str, port: u16) -> Option<ChannelId> {
        debug_assert_eq!(self.role, Role::Client, "only the client opens forward channels");
        if self.chans.len() >= MAX_FORWARD_CHANNELS {
            return None;
        }
        let id = self.alloc.next(KIND_FORWARD);
        self.chans.push(Chan::new(id, Some((host.to_string(), port))));
        Some(id)
    }

    fn chan(&self, id: ChannelId) -> Option<&Chan> {
        self.chans.iter().find(|c| c.id == id)
    }

    fn chan_mut(&mut self, id: ChannelId) -> Option<&mut Chan> {
        self.chans.iter_mut().find(|c| c.id == id)
    }

    /// Whether `id` is a live (not retired, not terminating) channel.
    pub fn live(&self, id: ChannelId) -> bool {
        self.chan(id).is_some_and(|c| c.term.is_none())
    }

    /// Bytes the outbound buffer still takes (§4.2: at zero the caller stops
    /// reading its socket).
    pub fn tx_room(&self, id: ChannelId) -> usize {
        self.chan(id).map_or(0, |c| {
            if c.term.is_some() || c.local_eof {
                0
            } else {
                FWD_BUF_MAX.saturating_sub(c.out.pending().len())
            }
        })
    }

    /// Queues bytes read from the local socket. The caller stays within
    /// [`tx_room`](Self::tx_room).
    pub fn push(&mut self, id: ChannelId, bytes: &[u8]) {
        if let Some(c) = self.chan_mut(id).filter(|c| c.term.is_none() && !c.local_eof) {
            c.out.push(bytes);
            self.stats.tx_bytes += bytes.len() as u64;
        }
    }

    /// The local socket reported end of input (§4.3).
    pub fn local_eof(&mut self, id: ChannelId) {
        if let Some(c) = self.chan_mut(id).filter(|c| c.term.is_none()) {
            c.local_eof = true;
        }
    }

    /// Gives the channel up (§5 abort): CLOSE goes to the peer.
    pub fn abort(&mut self, id: ChannelId) {
        self.terminate(id, FWD_FLAG_CLOSE, Vec::new());
    }

    /// Server end: the target could not be served (§3). FAIL with `reason`.
    pub fn fail(&mut self, id: ChannelId, reason: &str) {
        self.terminate(id, FWD_FLAG_FAIL, clamp_reason(reason));
    }

    fn terminate(&mut self, id: ChannelId, flag: u8, reason: Vec<u8>) {
        if let Some(c) = self.chan_mut(id).filter(|c| c.term.is_none()) {
            c.term = Some((flag, reason));
            c.send_due = true;
            c.rx.clear();
        }
    }

    /// Inbound bytes accepted and not yet written to the socket (the front
    /// contiguous run).
    pub fn rx_peek(&self, id: ChannelId) -> &[u8] {
        self.chan(id).map_or(&[], |c| c.rx.as_slices().0)
    }

    pub fn rx_len(&self, id: ChannelId) -> usize {
        self.chan(id).map_or(0, |c| c.rx.len())
    }

    /// `n` bytes of [`rx_peek`](Self::rx_peek) were written to the socket.
    /// Announces the reopened window (§4.2) once it has grown by a quarter
    /// of the buffer over what the peer was last told: often enough that a
    /// sender is not left waiting on its probe, rarely enough that a slow
    /// reader does not cost an instruction per read.
    pub fn rx_consume(&mut self, id: ChannelId, n: usize) {
        if let Some(c) = self.chan_mut(id) {
            let n = n.min(c.rx.len());
            c.rx.drain(..n);
            if c.window() as usize >= c.adv_window as usize + FWD_BUF_MAX / 4 {
                c.send_due = true;
            }
        }
    }

    /// The peer's stream has ended and every byte of it was accepted.
    pub fn peer_eof(&self, id: ChannelId) -> bool {
        self.chan(id).is_some_and(|c| c.peer_eof)
    }

    /// §5 orderly close reached: the caller flushes what [`rx_peek`] still
    /// holds, closes its socket and calls [`release`](Self::release).
    pub fn done(&self, id: ChannelId) -> bool {
        self.chan(id).is_some_and(Chan::done)
    }

    /// Retires a [`done`](Self::done) channel.
    pub fn release(&mut self, id: ChannelId) {
        if let Some(i) = self.chans.iter().position(|c| c.id == id) {
            let c = self.chans.remove(i);
            self.tombstone(id, FWD_FLAG_CLOSE, Vec::new(), false, c.out.end_offset(), c.recv_ack());
        }
    }

    #[cfg(test)]
    pub fn channel_count(&self) -> usize {
        self.chans.len()
    }

    pub fn stats(&self) -> ForwardStats {
        ForwardStats {
            channels: self.chans.len(),
            cwnd: self.cwnd,
            ..self.stats
        }
    }

    // -- the wire --

    /// Applies one inbound `forward` instruction.
    pub fn on_instruction(&mut self, id: ChannelId, payload: &[u8], now: u64, rto: u64) -> Vec<FwdEvent> {
        let mut events = Vec::new();
        let p = match ForwardPayload::decode(payload) {
            Ok(p) => p,
            Err(PayloadError::Truncated) => return events,
            Err(PayloadError::BadOpen) => {
                let known = self.chans.iter().any(|c| c.id == id)
                    || self.closed.iter().any(|t| t.id == id);
                if self.role == Role::Server && !known {
                    self.tombstone(id, FWD_FLAG_FAIL, clamp_reason("malformed open"), true, 0, 0);
                }
                return events;
            }
        };
        if p.flags & !FWD_FLAGS_KNOWN != 0 {
            return events; // §2: ignore, don't guess
        }
        let peer_term = p.flags & (FWD_FLAG_CLOSE | FWD_FLAG_FAIL) != 0;
        if let Some(t) = self.closed.iter_mut().find(|t| t.id == id) {
            if !peer_term {
                t.echo_due = true; // §5: a retired identifier answers CLOSE
            }
            return events;
        }
        let idx = match self.chans.iter().position(|c| c.id == id) {
            Some(i) => i,
            None => {
                if peer_term {
                    return events;
                }
                let Some((host, port)) = p.open.clone().filter(|_| self.role == Role::Server) else {
                    // A straggler on an identifier we no longer remember:
                    // answer CLOSE so the peer stops sending on it.
                    self.tombstone(id, FWD_FLAG_CLOSE, Vec::new(), true, 0, 0);
                    return events;
                };
                if !self.enabled {
                    let why = "TCP forwarding is disabled on this host (POSH_TCP_FORWARD=0)";
                    self.tombstone(id, FWD_FLAG_FAIL, clamp_reason(why), true, 0, 0);
                    return events;
                }
                if self.chans.len() >= MAX_FORWARD_CHANNELS {
                    let why = format!("too many forwarded connections (limit {MAX_FORWARD_CHANNELS})");
                    self.tombstone(id, FWD_FLAG_FAIL, clamp_reason(&why), true, 0, 0);
                    return events;
                }
                self.chans.push(Chan::new(id, None));
                events.push(FwdEvent::Opened { id, host, port });
                self.chans.len() - 1
            }
        };
        let ch = &mut self.chans[idx];
        if ch.term.is_some() {
            // We are closing; only the peer's own terminal matters now.
            if peer_term {
                let mut c = self.chans.remove(idx);
                let (flag, reason) = c.term.take().expect("checked above");
                self.tombstone(id, flag, reason, false, c.out.end_offset(), c.recv_ack());
            }
            return events;
        }
        // Any instruction from the peer proves our OPEN arrived (RFC 0011 §3.3).
        if std::mem::take(&mut ch.open_unconfirmed) {
            ch.retx_streak = 0;
            ch.timer = None;
        }

        // Acknowledgement of our stream; an acknowledged EOF is `end + 1`.
        let end = ch.out.end_offset();
        let base_before = ch.out.base();
        ch.out.ack(p.recv_ack.min(end));
        let acked = (ch.out.base() - base_before) as usize;
        let eof_newly = ch.local_eof && !ch.eof_acked && p.recv_ack > end;
        if eof_newly {
            ch.eof_acked = true;
        }
        if ch.next_send < ch.out.base() {
            ch.next_send = ch.out.base();
        }
        let window_same = p.recv_ack == ch.peer_ack && p.window == ch.peer_window;
        if p.recv_ack >= ch.peer_ack {
            ch.peer_ack = p.recv_ack;
            ch.peer_window = p.window;
        }
        let progress = acked > 0 || eof_newly;
        let mut cut = false;
        if progress {
            ch.retx_streak = 0;
            ch.dup_acks = 0;
            ch.timer = None; // re-armed by the next drain if anything is still out
        } else if p.data.is_empty()
            && p.flags == 0
            && window_same
            && ch.inflight() > 0
            && p.recv_ack == base_before
        {
            ch.dup_acks += 1;
            if ch.dup_acks == DUP_ACK_THRESHOLD {
                // The receiver is discarding out-of-order data behind a gap:
                // resume from the acknowledged offset now.
                self.stats.retx_bytes += ch.inflight() as u64;
                ch.next_send = ch.out.base();
                ch.eof_sent = false;
                ch.timer = None;
                cut = true;
            }
        }

        if peer_term {
            if p.flags & FWD_FLAG_CLOSE != 0 && ch.local_eof && ch.eof_acked && ch.peer_eof {
                // §5: the peer retired after an orderly close and is answering
                // our retransmitted EOF. Nothing was lost.
                ch.peer_closed = true;
            } else {
                let reason = (p.flags & FWD_FLAG_FAIL != 0)
                    .then(|| String::from_utf8_lossy(&p.data).into_owned());
                let c = self.chans.remove(idx);
                // Answer once (`echo_due`): the closing side retransmits its
                // terminal until it hears one back on the identifier.
                self.tombstone(id, FWD_FLAG_CLOSE, Vec::new(), true, c.out.end_offset(), c.recv_ack());
                events.push(FwdEvent::Closed { id, reason });
            }
            self.after_ack(acked, cut, now, rto);
            return events;
        }

        // The peer's stream.
        if !p.data.is_empty() {
            if p.send_base <= ch.rx_next {
                let skip = (ch.rx_next - p.send_base) as usize;
                if skip < p.data.len() {
                    let fresh = &p.data[skip..];
                    let take = fresh.len().min(FWD_BUF_MAX.saturating_sub(ch.rx.len()));
                    ch.rx.extend(&fresh[..take]);
                    ch.rx_next += take as u64;
                    self.stats.rx_bytes += take as u64;
                }
            }
            // Fresh data, a duplicate (our acknowledgement was lost) and a gap
            // (§4.1) all want one instruction back.
            ch.send_due = true;
        }
        if p.flags & FWD_FLAG_EOF != 0 {
            if !ch.peer_eof && p.send_base + p.data.len() as u64 == ch.rx_next {
                ch.peer_eof = true;
                events.push(FwdEvent::PeerEof { id });
            }
            ch.send_due = true;
        }
        if p.flags & FWD_FLAG_PING != 0 {
            ch.send_due = true;
        }
        self.after_ack(acked, cut, now, rto);
        events
    }

    /// §4.4 bookkeeping after an acknowledgement was applied.
    fn after_ack(&mut self, acked: usize, cut: bool, now: u64, rto: u64) {
        if cut {
            self.cut(now, rto);
        } else if acked > 0 && self.congestion {
            let step = (FWD_DATA_MAX * acked / self.cwnd.max(1)).max(1);
            self.cwnd = (self.cwnd + step).min(CWND_MAX);
        }
    }

    /// Multiplicative decrease, at most once per `rto`.
    fn cut(&mut self, now: u64, rto: u64) {
        if !self.congestion || self.last_cut.is_some_and(|t| now.saturating_sub(t) < rto) {
            return;
        }
        self.last_cut = Some(now);
        self.cwnd = (self.cwnd / 2).max(CWND_FLOOR);
        self.stats.cuts += 1;
    }

    /// Everything due now, as `(channel, payload)` for the caller to seal in
    /// the RFC 0011 envelope and fragment.
    pub fn outgoing(&mut self, now: u64, rto: u64) -> Vec<(ChannelId, Vec<u8>)> {
        let mut out = Vec::new();
        for t in &mut self.closed {
            if std::mem::take(&mut t.echo_due) {
                out.push((
                    t.id,
                    ForwardPayload {
                        flags: t.flag,
                        send_base: t.final_base,
                        recv_ack: t.final_ack,
                        window: 0,
                        open: None,
                        data: t.reason.clone(),
                    }
                    .encode(),
                ));
            }
        }
        // Fairness under a binding in-flight bound: rotate the service order.
        if self.chans.len() > 1 {
            self.chans.rotate_left(1);
        }
        self.drain_capped = false;
        let mut total_inflight: usize = self.chans.iter().map(Chan::inflight).sum();
        let mut drained = 0usize;
        let mut cut = false;
        let mut i = 0;
        while i < self.chans.len() {
            let ch = &mut self.chans[i];

            // A terminal replaces everything else on the channel.
            if let Some((flag, reason)) = ch.term.clone() {
                let fire = ch.timer.is_some_and(|t| {
                    now.saturating_sub(t) >= util::backoff(rto, ch.retx_streak, BACKOFF_SHIFT_MAX)
                });
                if ch.send_due || fire {
                    out.push((
                        ch.id,
                        ForwardPayload {
                            flags: flag,
                            send_base: ch.out.end_offset(),
                            recv_ack: ch.recv_ack(),
                            window: 0,
                            open: None,
                            data: reason.clone(),
                        }
                        .encode(),
                    ));
                    if fire && self.congestion {
                        ch.retx_streak = ch.retx_streak.saturating_add(1);
                    }
                    ch.term_sends += 1;
                    ch.send_due = false;
                    ch.timer = Some(now);
                }
                if ch.term_sends >= TERM_RETRANSMITS {
                    let c = self.chans.remove(i);
                    self.tombstone(c.id, flag, reason, false, c.out.end_offset(), c.recv_ack());
                    continue;
                }
                i += 1;
                continue;
            }

            // The retransmission timer.
            if !ch.wants_timer() {
                ch.timer = None;
            } else if let Some(t) = ch.timer {
                if now.saturating_sub(t) >= util::backoff(rto, ch.retx_streak, BACKOFF_SHIFT_MAX) {
                    if self.congestion {
                        ch.retx_streak = ch.retx_streak.saturating_add(1);
                    }
                    if ch.inflight() > 0 {
                        // Go-back-N (§4.1): resume from the acknowledged offset.
                        self.stats.retx_bytes += ch.inflight() as u64;
                        total_inflight -= ch.inflight();
                        ch.next_send = ch.out.base();
                        cut = true;
                    }
                    ch.eof_sent = false;
                    if ch.window_blocked() {
                        ch.ping_out = true; // §4.2 window probe
                    }
                    ch.send_due = true;
                    ch.timer = Some(now);
                }
            }

            // Data, within the peer's window, the in-flight bound and the
            // per-drain cap; then at most one bare instruction if one is owed.
            loop {
                let end = ch.out.end_offset();
                let by_window = ch.window_limit().min(end).saturating_sub(ch.next_send) as usize;
                let by_cwnd = self.cwnd.saturating_sub(total_inflight);
                let by_drain = DRAIN_MAX - drained;
                let n = FWD_DATA_MAX.min(by_window).min(by_cwnd).min(by_drain);
                if n < by_window.min(by_cwnd) && by_drain == n {
                    self.drain_capped = true;
                }
                let eof_now = ch.local_eof && !ch.eof_acked && ch.next_send + n as u64 == end;
                if n == 0 && !ch.send_due && !(eof_now && !ch.eof_sent) {
                    break;
                }
                let mut flags = 0u8;
                if ch.open_unconfirmed {
                    flags |= FWD_FLAG_OPEN;
                }
                if eof_now {
                    flags |= FWD_FLAG_EOF;
                    ch.eof_sent = true;
                }
                if std::mem::take(&mut ch.ping_out) {
                    flags |= FWD_FLAG_PING;
                }
                let at = (ch.next_send - ch.out.base()) as usize;
                let window = ch.window();
                out.push((
                    ch.id,
                    ForwardPayload {
                        flags,
                        send_base: ch.next_send,
                        recv_ack: ch.recv_ack(),
                        window,
                        open: if ch.open_unconfirmed { ch.target.clone() } else { None },
                        data: ch.out.pending()[at..at + n].to_vec(),
                    }
                    .encode(),
                ));
                ch.adv_window = window;
                ch.next_send += n as u64;
                ch.send_due = false;
                total_inflight += n;
                drained += n;
                if n == 0 {
                    break;
                }
            }
            if ch.timer.is_none() && ch.wants_timer() {
                ch.timer = Some(now);
            }
            i += 1;
        }
        if cut {
            self.cut(now, rto);
        }
        out
    }

    /// Earliest moment [`outgoing`](Self::outgoing) would emit, for the
    /// caller's poll deadline. `None` when idle.
    pub fn next_deadline(&self, rto: u64) -> Option<u64> {
        let mut due: Option<u64> = None;
        let mut fold = |t: u64| due = Some(due.map_or(t, |d| d.min(t)));
        if self.drain_capped || self.closed.iter().any(|t| t.echo_due) {
            fold(0);
        }
        for ch in &self.chans {
            if ch.send_due || (ch.done() && ch.rx.is_empty()) {
                // Owed an instruction, or finished and waiting only for the
                // socket layer's next pass to retire it.
                fold(0);
            } else if let Some(t) = ch.timer {
                fold(t + util::backoff(rto, ch.retx_streak, BACKOFF_SHIFT_MAX));
            }
        }
        due
    }

    fn tombstone(
        &mut self,
        id: ChannelId,
        flag: u8,
        reason: Vec<u8>,
        echo_due: bool,
        final_base: u64,
        final_ack: u64,
    ) {
        if self.closed.len() >= CLOSED_CHANNEL_MEMORY {
            self.closed.remove(0);
        }
        self.closed.push(Tombstone {
            id,
            flag,
            reason,
            echo_due,
            final_base,
            final_ack,
        });
    }
}

fn clamp_reason(reason: &str) -> Vec<u8> {
    let mut end = reason.len().min(FAIL_REASON_MAX);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason.as_bytes()[..end].to_vec()
}

// ---------------------------------------------------------------------------
// The TCP sockets.

/// Read-syscall buffer for one socket read.
const SOCKET_READ_BUF: usize = 16 * 1024;
/// How long the remote side waits for a target to accept (FDR 0023 lever).
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// One TCP connection riding a channel: accepted on a listener (client end)
/// or connected to the target (server end).
struct PumpConn {
    id: ChannelId,
    stream: TcpStream,
    /// Client end: the IPC connection whose forward this is. 0 on the server.
    owner: u64,
    /// What the user calls this connection in a notice.
    label: String,
    read_eof: bool,
    write_shut: bool,
}

/// What ended a connection that the user should hear about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForwardNotice {
    pub owner: u64,
    pub text: String,
}

/// The byte pump between TCP sockets and a [`ForwardMux`], identical on both
/// ends: socket reads feed the outbound stream while it has room, accepted
/// inbound bytes are written out non-blocking, and the half-close and close
/// rules of RFC 0017 §4.3/§5 are applied to the sockets.
#[derive(Default)]
pub struct ForwardPump {
    conns: Vec<PumpConn>,
}

impl ForwardPump {
    pub fn new() -> ForwardPump {
        ForwardPump::default()
    }

    pub fn len(&self) -> usize {
        self.conns.len()
    }

    pub fn add(&mut self, id: ChannelId, stream: TcpStream, owner: u64, label: String) {
        let _ = stream.set_nonblocking(true);
        let _ = stream.set_nodelay(true);
        self.conns.push(PumpConn {
            id,
            stream,
            owner,
            label,
            read_eof: false,
            write_shut: false,
        });
    }

    /// The fds to poll: readable while the outbound stream has room (§4.2:
    /// otherwise the pressure is left in the kernel), writable while accepted
    /// bytes wait.
    pub fn pollfds(&self, mux: &ForwardMux) -> Vec<libc::pollfd> {
        self.conns
            .iter()
            .map(|c| {
                let mut events = 0;
                if !c.read_eof && mux.tx_room(c.id) > 0 {
                    events |= libc::POLLIN;
                }
                if mux.rx_len(c.id) > 0 {
                    events |= libc::POLLOUT;
                }
                // Nothing to wait for: keep the slot but ignore the fd, so a
                // half-closed socket's hangup cannot spin the loop.
                let fd = if events == 0 { -1 } else { c.stream.as_raw_fd() };
                util::pollfd(fd, events)
            })
            .collect()
    }

    /// One service pass. `fds` is what [`pollfds`](Self::pollfds) returned,
    /// after the poll.
    pub fn service(&mut self, mux: &mut ForwardMux, fds: &[libc::pollfd]) {
        let readable = |fd: RawFd| {
            fds.iter().any(|p| {
                p.fd == fd && p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
            })
        };
        let mut i = 0;
        while i < self.conns.len() {
            let c = &mut self.conns[i];
            let id = c.id;
            if !mux.live(id) {
                // The channel ended without an orderly close.
                reset(&c.stream);
                self.conns.remove(i);
                continue;
            }
            let mut broken = false;
            if !c.read_eof && readable(c.stream.as_raw_fd()) {
                let mut buf = [0u8; SOCKET_READ_BUF];
                loop {
                    let room = mux.tx_room(id).min(buf.len());
                    if room == 0 {
                        break;
                    }
                    match c.stream.read(&mut buf[..room]) {
                        Ok(0) => {
                            c.read_eof = true;
                            mux.local_eof(id);
                            break;
                        }
                        Ok(n) => mux.push(id, &buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => {
                            broken = true;
                            break;
                        }
                    }
                }
            }
            while !broken && mux.rx_len(id) > 0 {
                match c.stream.write(mux.rx_peek(id)) {
                    Ok(0) => broken = true,
                    Ok(n) => mux.rx_consume(id, n),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => broken = true,
                }
            }
            if broken {
                mux.abort(id);
                reset(&c.stream);
                self.conns.remove(i);
                continue;
            }
            if mux.rx_len(id) == 0 {
                if mux.peer_eof(id) && !c.write_shut {
                    let _ = c.stream.shutdown(std::net::Shutdown::Write);
                    c.write_shut = true;
                }
                if mux.done(id) {
                    mux.release(id);
                    self.conns.remove(i);
                    continue;
                }
            }
            i += 1;
        }
    }

    /// Applies the engine's events to the sockets. A channel the peer ended
    /// abnormally has its socket reset (§5), and a FAIL becomes a notice for
    /// the forward's owner.
    pub fn on_events(&mut self, events: &[FwdEvent]) -> Vec<ForwardNotice> {
        let mut notices = Vec::new();
        for ev in events {
            let FwdEvent::Closed { id, reason } = ev else {
                continue;
            };
            let Some(i) = self.conns.iter().position(|c| c.id == *id) else {
                continue;
            };
            let c = self.conns.remove(i);
            reset(&c.stream);
            if let Some(reason) = reason {
                notices.push(ForwardNotice {
                    owner: c.owner,
                    text: format!("forward {}: the remote host says: {reason}", c.label),
                });
            }
        }
        notices
    }

    /// Client end: an invocation went away. Its connections are aborted.
    pub fn drop_owner(&mut self, owner: u64, mux: &mut ForwardMux) {
        self.conns.retain(|c| {
            if c.owner != owner {
                return true;
            }
            mux.abort(c.id);
            reset(&c.stream);
            false
        });
    }

    /// The transport was rebuilt (RFC 0017 §8): every connection is gone.
    pub fn close_all(&mut self) {
        for c in self.conns.drain(..) {
            reset(&c.stream);
        }
    }
}

/// Arranges for the close of `stream` to send a reset rather than an orderly
/// end, so the local peer does not take a truncated stream for a whole one.
fn reset(stream: &TcpStream) {
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    // SAFETY: a valid fd, and a pointer/length pair describing `linger`.
    unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            std::ptr::addr_of!(linger).cast(),
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
}

/// Client end: one bound forwarding listener and whose it is.
pub struct ForwardListener {
    pub owner: u64,
    pub listener: TcpListener,
    pub spec: ForwardSpec,
}

/// Binds every spec, or none: the first failure drops the listeners already
/// bound and reports the address that failed (FDR 0023: all or nothing).
pub fn bind_all(specs: &[ForwardSpec], owner: u64) -> std::result::Result<Vec<ForwardListener>, String> {
    let mut bound = Vec::new();
    for spec in specs {
        let label = spec.bind_label();
        let addr = match spec.bind_host.parse::<IpAddr>() {
            Ok(ip) => Ok(SocketAddr::new(ip, spec.bind_port)),
            Err(_) => (spec.bind_host.as_str(), spec.bind_port)
                .to_socket_addrs()
                .and_then(|mut a| {
                    a.next().ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, "no address")
                    })
                }),
        };
        let listener = addr
            .and_then(TcpListener::bind)
            .and_then(|l| l.set_nonblocking(true).map(|()| l))
            .map_err(|e| format!("cannot listen on {label}: {e}"))?;
        bound.push(ForwardListener {
            owner,
            listener,
            spec: spec.clone(),
        });
    }
    Ok(bound)
}

/// Client end: accepts everything pending on the listeners and opens a
/// channel for each connection. A connection past the §6 bound is closed.
///
/// Returns whether an accept failed for a reason other than "nothing
/// pending" (out of descriptors, say). The listener stays readable in that
/// state, so the caller must stop polling the listeners for a moment or its
/// loop would spin.
pub fn accept_pending(
    listeners: &[ForwardListener],
    mux: &mut ForwardMux,
    pump: &mut ForwardPump,
) -> bool {
    let mut failed = false;
    for l in listeners {
        loop {
            match l.listener.accept() {
                Ok((stream, _)) => match mux.open(&l.spec.host, l.spec.port) {
                    Some(id) => pump.add(id, stream, l.owner, l.spec.bind_label()),
                    None => {
                        util::log_write(
                            "warn",
                            &format!(
                                "forward {}: connection refused, {MAX_FORWARD_CHANNELS} already open",
                                l.spec.bind_label()
                            ),
                        );
                        reset(&stream);
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    // Out of descriptors and the like: the pending connection
                    // stays in the queue.
                    util::log_write(
                        "warn",
                        &format!("forward {}: accept failed: {e}", l.spec.bind_label()),
                    );
                    failed = true;
                    break;
                }
            }
        }
    }
    failed
}

type ConnectResult = (ChannelId, std::result::Result<TcpStream, String>);

/// Server end: connects to targets off the poll loop. Resolution and connect
/// can each block for seconds, and the loop that calls this also carries
/// every session on the connection, so each connect runs on a short-lived
/// thread and reports through a channel the loop drains.
pub struct ForwardConnector {
    tx: std::sync::mpsc::Sender<ConnectResult>,
    rx: std::sync::mpsc::Receiver<ConnectResult>,
    pending: usize,
}

impl Default for ForwardConnector {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        ForwardConnector { tx, rx, pending: 0 }
    }
}

impl ForwardConnector {
    pub fn new() -> ForwardConnector {
        ForwardConnector::default()
    }

    /// Connects still in progress. While nonzero the loop polls with a short
    /// timeout, since a finished connect has no fd to wake it.
    pub fn pending(&self) -> usize {
        self.pending
    }

    /// Starts one connect. A thread that cannot be started is that
    /// connection's failure, reported like any other: this loop carries
    /// every session on the connection and must not panic for one of them.
    /// Threads are bounded by the channel bound (one per open channel, and
    /// each ends within [`CONNECT_TIMEOUT`] per address).
    pub fn start(&mut self, id: ChannelId, host: String, port: u16) {
        let tx = self.tx.clone();
        let fail = self.tx.clone();
        let spawned = std::thread::Builder::new()
            .name("posh-forward-connect".to_string())
            .spawn(move || {
                let _ = tx.send((id, connect_target(&host, port)));
            });
        self.pending += 1;
        if let Err(e) = spawned {
            let _ = fail.send((id, Err(format!("could not start a connection: {e}"))));
        }
    }

    /// Hands finished connects to the pump, or fails their channels.
    pub fn collect(&mut self, mux: &mut ForwardMux, pump: &mut ForwardPump) {
        while let Ok((id, result)) = self.rx.try_recv() {
            self.pending = self.pending.saturating_sub(1);
            match result {
                // The client gave the connection up while we were connecting.
                Ok(_) if !mux.live(id) => {}
                Ok(stream) => pump.add(id, stream, 0, String::new()),
                Err(reason) => {
                    util::log_write("info", &format!("forward channel {}: {reason}", id.ordinal()));
                    mux.fail(id, &reason);
                }
            }
        }
    }
}

fn connect_target(host: &str, port: u16) -> std::result::Result<TcpStream, String> {
    let label = host_port_label(host, port);
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("could not resolve {host}: {e}"))?;
    let mut last = format!("could not resolve {host}: no address");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = format!("could not connect to {label}: {e}"),
        }
    }
    Err(last)
}

/// The remote host's kill switch (FDR 0023): `POSH_TCP_FORWARD=0` in the
/// `posh-server` environment. Default on; the shared off-switch spellings.
pub fn server_enabled() -> bool {
    util::parse_default_on_gate(std::env::var("POSH_TCP_FORWARD").ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(bind_host: &str, bind_port: u16, host: &str, port: u16) -> ForwardSpec {
        ForwardSpec {
            bind_host: bind_host.into(),
            bind_port,
            host: host.into(),
            port,
        }
    }

    #[test]
    fn spec_parses_the_openssh_forms() {
        assert_eq!(
            ForwardSpec::parse("5173:127.0.0.1:5173").unwrap(),
            spec("127.0.0.1", 5173, "127.0.0.1", 5173)
        );
        assert_eq!(
            ForwardSpec::parse("8080:db.internal:5432").unwrap(),
            spec("127.0.0.1", 8080, "db.internal", 5432)
        );
        assert_eq!(
            ForwardSpec::parse("localhost:8080:example:80").unwrap(),
            spec("127.0.0.1", 8080, "example", 80)
        );
        assert_eq!(
            ForwardSpec::parse("192.0.2.7:8080:example:80").unwrap(),
            spec("192.0.2.7", 8080, "example", 80)
        );
        // An empty bind address and `*` both mean every address, and only
        // when written.
        assert_eq!(ForwardSpec::parse(":8080:h:80").unwrap().bind_host, "0.0.0.0");
        assert_eq!(ForwardSpec::parse("*:8080:h:80").unwrap().bind_host, "0.0.0.0");
        // Bracketed IPv6 on either side, stored without brackets.
        assert_eq!(
            ForwardSpec::parse("[::1]:8080:[2001:db8::2]:443").unwrap(),
            spec("::1", 8080, "2001:db8::2", 443)
        );
        assert_eq!(ForwardSpec::parse("8080:[::1]:80").unwrap(), spec("127.0.0.1", 8080, "::1", 80));
    }

    #[test]
    fn spec_labels_bracket_ipv6() {
        let s = ForwardSpec::parse("[::1]:8080:[2001:db8::2]:443").unwrap();
        assert_eq!(s.bind_label(), "[::1]:8080");
        assert_eq!(s.target_label(), "[2001:db8::2]:443");
        assert_eq!(ForwardSpec::parse("1:h:2").unwrap().bind_label(), "127.0.0.1:1");
    }

    #[test]
    fn spec_rejects_malformed_values_naming_the_grammar() {
        for bad in [
            "",
            "5173",
            "5173:host",
            "a:b:c:d:e",
            "0:host:80",
            "80:host:0",
            "80:host:99999",
            "x:host:80",
            "80::80",
            "::1:8080:h:80",
            "[::1:8080:h:80",
            "80:ho st:80",
            "80:h]:80",
        ] {
            let err = ForwardSpec::parse(bad).unwrap_err().to_string();
            assert!(
                err.contains("[bind_address:]port:host:hostport"),
                "{bad:?} gave {err:?}"
            );
        }
    }

    #[test]
    fn specs_roundtrip_through_the_ipc_encoding() {
        let specs = vec![
            ForwardSpec::parse("5173:127.0.0.1:5173").unwrap(),
            ForwardSpec::parse("[::1]:8790:[::1]:8790").unwrap(),
        ];
        assert_eq!(decode_specs(&encode_specs(&specs)).unwrap(), specs);
        assert_eq!(decode_specs(b""), None);
        assert_eq!(decode_specs(b"a\tb\n"), None);
        assert_eq!(decode_specs(b"h\t0\th\t1\n"), None);
    }

    #[test]
    fn payload_roundtrips_with_and_without_an_open_body() {
        let plain = ForwardPayload {
            flags: FWD_FLAG_EOF,
            send_base: 7,
            recv_ack: 9,
            window: 4096,
            open: None,
            data: b"tail".to_vec(),
        };
        assert_eq!(ForwardPayload::decode(&plain.encode()).unwrap(), plain);
        assert_eq!(plain.encode().len(), FWD_HEADER_LEN + 4);
        let open = ForwardPayload {
            flags: FWD_FLAG_OPEN,
            send_base: 0,
            recv_ack: 0,
            window: 1,
            open: Some(("2001:db8::2".into(), 443)),
            data: b"GET /".to_vec(),
        };
        assert_eq!(ForwardPayload::decode(&open.encode()).unwrap(), open);
    }

    #[test]
    fn payload_rejects_a_short_header_and_a_bad_open_body() {
        let wire = ForwardPayload {
            flags: FWD_FLAG_OPEN,
            send_base: 0,
            recv_ack: 0,
            window: 0,
            open: Some(("host".into(), 80)),
            data: Vec::new(),
        }
        .encode();
        for cut in 0..FWD_HEADER_LEN {
            assert_eq!(ForwardPayload::decode(&wire[..cut]), Err(PayloadError::Truncated));
        }
        for cut in FWD_HEADER_LEN..wire.len() {
            assert_eq!(ForwardPayload::decode(&wire[..cut]), Err(PayloadError::BadOpen), "cut={cut}");
        }
        // A zero port and an empty host are bad open bodies too.
        let mut zero_port = wire.clone();
        zero_port[FWD_HEADER_LEN] = 0;
        zero_port[FWD_HEADER_LEN + 1] = 0;
        assert_eq!(ForwardPayload::decode(&zero_port), Err(PayloadError::BadOpen));
        let mut no_host = wire[..FWD_HEADER_LEN + 3].to_vec();
        no_host[FWD_HEADER_LEN + 2] = 0;
        assert_eq!(ForwardPayload::decode(&no_host), Err(PayloadError::BadOpen));
    }

    // -- the engine, in virtual time ---------------------------------------

    const RTO: u64 = 100;

    /// A deterministic link: drops, duplicates and reorders by a seeded
    /// xorshift, or passes everything when `lossy` is false.
    struct Link {
        seed: u64,
        lossy: bool,
    }

    impl Link {
        fn clean() -> Link {
            Link { seed: 1, lossy: false }
        }
        fn lossy(seed: u64) -> Link {
            Link { seed: seed.max(1), lossy: true }
        }
        fn roll(&mut self) -> u64 {
            self.seed ^= self.seed << 13;
            self.seed ^= self.seed >> 7;
            self.seed ^= self.seed << 17;
            self.seed % 100
        }
        /// Carries one drain's instructions, impaired.
        fn carry(&mut self, mut batch: Vec<(ChannelId, Vec<u8>)>) -> Vec<(ChannelId, Vec<u8>)> {
            if !self.lossy {
                return batch;
            }
            let mut out = Vec::new();
            if self.roll() < 20 {
                batch.reverse();
            }
            for m in batch {
                match self.roll() {
                    0..=14 => {}
                    15..=24 => {
                        out.push(m.clone());
                        out.push(m);
                    }
                    _ => out.push(m),
                }
            }
            out
        }
    }

    /// One exchange in each direction at virtual time `now`.
    fn step(
        c: &mut ForwardMux,
        s: &mut ForwardMux,
        link: &mut Link,
        now: u64,
    ) -> (Vec<FwdEvent>, Vec<FwdEvent>) {
        let (mut ce, mut se) = (Vec::new(), Vec::new());
        for (id, wire) in link.carry(c.outgoing(now, RTO)) {
            se.extend(s.on_instruction(id, &wire, now, RTO));
        }
        for (id, wire) in link.carry(s.outgoing(now, RTO)) {
            ce.extend(c.on_instruction(id, &wire, now, RTO));
        }
        (ce, se)
    }

    /// Moves everything `mux` accepted on `id` into `sink`, as a socket
    /// writer that never blocks would.
    fn drain_rx(mux: &mut ForwardMux, id: ChannelId, sink: &mut Vec<u8>) {
        loop {
            let chunk = mux.rx_peek(id).to_vec();
            if chunk.is_empty() {
                break;
            }
            sink.extend_from_slice(&chunk);
            mux.rx_consume(id, chunk.len());
        }
    }

    fn pattern(len: usize, salt: u8) -> Vec<u8> {
        (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(salt)).collect()
    }

    #[test]
    fn open_carries_the_target_and_data_flows_both_ways_to_an_orderly_close() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let mut link = Link::clean();
        let id = c.open("127.0.0.1", 5173).unwrap();
        assert_eq!(id.kind(), KIND_FORWARD);
        assert!(!id.server_initiated());
        c.push(id, b"GET / HTTP/1.0\r\n\r\n");
        let (_, se) = step(&mut c, &mut s, &mut link, 0);
        assert_eq!(
            se,
            vec![FwdEvent::Opened {
                id,
                host: "127.0.0.1".into(),
                port: 5173
            }],
            "the OPEN carries the target, and the request rides with it"
        );
        let mut got = Vec::new();
        drain_rx(&mut s, id, &mut got);
        assert_eq!(got, b"GET / HTTP/1.0\r\n\r\n");

        // The client half-closes; the server still answers, then ends.
        c.local_eof(id);
        let (_, se) = step(&mut c, &mut s, &mut link, 1);
        assert_eq!(se, vec![FwdEvent::PeerEof { id }]);
        assert!(s.peer_eof(id) && !s.done(id));
        s.push(id, b"HTTP/1.0 200 OK\r\n\r\nhello");
        s.local_eof(id);
        let mut reply = Vec::new();
        let mut ce_all = Vec::new();
        for now in 2..6 {
            let (ce, _) = step(&mut c, &mut s, &mut link, now);
            ce_all.extend(ce);
            drain_rx(&mut c, id, &mut reply);
        }
        assert_eq!(reply, b"HTTP/1.0 200 OK\r\n\r\nhello", "a half-close does not lose the reply");
        assert_eq!(ce_all, vec![FwdEvent::PeerEof { id }]);
        assert!(c.done(id) && s.done(id), "both streams ended and were acknowledged");
        c.release(id);
        s.release(id);
        assert_eq!((c.channel_count(), s.channel_count()), (0, 0));
        // §5: an orderly close puts no CLOSE on the wire.
        assert!(c.outgoing(10, RTO).is_empty() && s.outgoing(10, RTO).is_empty());
    }

    #[test]
    fn megabytes_survive_loss_duplication_and_reordering_byte_for_byte() {
        for seed in [3u64, 17, 4242] {
            let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
            let mut link = Link::lossy(seed);
            let id = c.open("target", 80).unwrap();
            let up = pattern(700_000, 1);
            let down = pattern(900_000, 2);
            let (mut up_at, mut down_at) = (0usize, 0usize);
            let (mut got_up, mut got_down) = (Vec::new(), Vec::new());
            let mut now = 0u64;
            let mut finished = false;
            while now < 2_000_000 {
                let room = c.tx_room(id).min(up.len() - up_at);
                c.push(id, &up[up_at..up_at + room]);
                up_at += room;
                if up_at == up.len() {
                    c.local_eof(id);
                }
                if s.live(id) {
                    let room = s.tx_room(id).min(down.len() - down_at);
                    s.push(id, &down[down_at..down_at + room]);
                    down_at += room;
                    if down_at == down.len() {
                        s.local_eof(id);
                    }
                }
                step(&mut c, &mut s, &mut link, now);
                drain_rx(&mut s, id, &mut got_up);
                drain_rx(&mut c, id, &mut got_down);
                if c.done(id) && s.done(id) {
                    finished = true;
                    break;
                }
                now += 10;
            }
            assert!(finished, "seed {seed}: the transfer never completed");
            assert!(got_up == up, "seed {seed}: client→server stream differs");
            assert!(got_down == down, "seed {seed}: server→client stream differs");
            assert!(c.stats().retx_bytes > 0, "seed {seed}: the link dropped nothing?");
        }
    }

    #[test]
    fn a_reader_that_stops_holds_the_sender_at_the_window_and_memory_stays_bounded() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let mut link = Link::clean();
        let id = c.open("target", 80).unwrap();
        let data = pattern(2 * 1024 * 1024, 5);
        let mut at = 0usize;
        // The server never drains: its socket writer is stalled.
        for now in 0..2_000u64 {
            let room = c.tx_room(id).min(data.len() - at);
            c.push(id, &data[at..at + room]);
            at += room;
            step(&mut c, &mut s, &mut link, now * 10);
        }
        assert_eq!(s.rx_len(id), FWD_BUF_MAX, "the receiver filled exactly its window");
        assert!(at <= 2 * FWD_BUF_MAX, "the sender took no more than both buffers ({at})");
        assert_eq!(c.tx_room(id), 0, "and now stops reading its socket");

        // The reader resumes: everything arrives, in order.
        let mut got = Vec::new();
        let mut now = 20_000u64;
        while got.len() < data.len() && now < 2_000_000 {
            drain_rx(&mut s, id, &mut got);
            let room = c.tx_room(id).min(data.len() - at);
            c.push(id, &data[at..at + room]);
            at += room;
            step(&mut c, &mut s, &mut link, now);
            now += 10;
        }
        assert!(got == data, "the stream resumed intact after the stall");
    }

    #[test]
    fn the_window_probe_recovers_a_lost_reopening() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let mut link = Link::clean();
        let id = c.open("target", 80).unwrap();
        let data = pattern(FWD_BUF_MAX + 64 * 1024, 9);
        let mut at = 0usize;
        for now in 0..400u64 {
            let room = c.tx_room(id).min(data.len() - at);
            c.push(id, &data[at..at + room]);
            at += room;
            step(&mut c, &mut s, &mut link, now * 10);
        }
        assert_eq!(s.rx_len(id), FWD_BUF_MAX);
        // The reader drains, but the instruction announcing the reopened
        // window is lost.
        let mut got = Vec::new();
        drain_rx(&mut s, id, &mut got);
        let lost = s.outgoing(4_000, RTO);
        assert!(!lost.is_empty(), "a reopened window is announced");
        // Nothing moves until the sender's probe asks.
        let mut now = 4_010u64;
        let mut pinged = false;
        while got.len() < data.len() && now < 60_000 {
            for (cid, wire) in c.outgoing(now, RTO) {
                pinged |= ForwardPayload::decode(&wire).unwrap().flags & FWD_FLAG_PING != 0;
                s.on_instruction(cid, &wire, now, RTO);
            }
            for (sid, wire) in s.outgoing(now, RTO) {
                c.on_instruction(sid, &wire, now, RTO);
            }
            drain_rx(&mut s, id, &mut got);
            now += 10;
        }
        assert!(pinged, "the blocked sender probed with PING");
        assert!(got == data, "and the stream resumed after the probe was answered");
    }

    #[test]
    fn a_retired_identifier_answers_a_retransmitted_eof_with_close() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let mut link = Link::clean();
        let id = c.open("target", 80).unwrap();
        c.push(id, b"ping");
        c.local_eof(id);
        step(&mut c, &mut s, &mut link, 0);
        let mut sink = Vec::new();
        drain_rx(&mut s, id, &mut sink);
        // The server ends its stream; the client accepts the EOF and owes the
        // final acknowledgement — which is lost.
        s.local_eof(id);
        for (sid, wire) in s.outgoing(1, RTO) {
            c.on_instruction(sid, &wire, 1, RTO);
        }
        let final_ack = c.outgoing(2, RTO);
        assert_eq!(final_ack.len(), 1);
        assert!(c.done(id), "the client is finished and retires");
        c.release(id);
        assert!(!s.done(id), "the server never saw its EOF acknowledged");
        // The server's timer retransmits the EOF; the client's tombstone
        // answers CLOSE covering it; the server finishes cleanly.
        let mut closed_event = false;
        for now in (200..2_000).step_by(100) {
            for (sid, wire) in s.outgoing(now, RTO) {
                c.on_instruction(sid, &wire, now, RTO);
            }
            for (cid, wire) in c.outgoing(now, RTO) {
                let p = ForwardPayload::decode(&wire).unwrap();
                assert_ne!(p.flags & FWD_FLAG_CLOSE, 0, "a retired identifier answers CLOSE");
                closed_event |= !s.on_instruction(cid, &wire, now, RTO).is_empty();
            }
            if s.done(id) {
                break;
            }
        }
        assert!(s.done(id), "the server finished on the CLOSE that covers its EOF");
        assert!(!closed_event, "an orderly close is not reported as an abort");
    }

    #[test]
    fn a_failed_target_fails_that_channel_only_and_carries_the_reason() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let mut link = Link::clean();
        let good = c.open("127.0.0.1", 5173).unwrap();
        let bad = c.open("127.0.0.1", 8790).unwrap();
        step(&mut c, &mut s, &mut link, 0);
        s.fail(bad, "could not connect to 127.0.0.1:8790: Connection refused");
        let (ce, _) = step(&mut c, &mut s, &mut link, 1);
        assert_eq!(
            ce,
            vec![FwdEvent::Closed {
                id: bad,
                reason: Some("could not connect to 127.0.0.1:8790: Connection refused".into())
            }]
        );
        assert!(!c.live(bad) && c.live(good), "the other forward is untouched");
        s.push(good, b"still here");
        step(&mut c, &mut s, &mut link, 2);
        let mut got = Vec::new();
        drain_rx(&mut c, good, &mut got);
        assert_eq!(got, b"still here");
    }

    #[test]
    fn an_abort_reaches_the_peer_as_a_reasonless_close() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let mut link = Link::clean();
        let id = c.open("target", 80).unwrap();
        step(&mut c, &mut s, &mut link, 0);
        c.abort(id);
        let (_, se) = step(&mut c, &mut s, &mut link, 1);
        assert_eq!(se, vec![FwdEvent::Closed { id, reason: None }]);
        assert_eq!(s.channel_count(), 0);
        // The closing side retires after its retransmission quota.
        for now in (100..1_000).step_by(100) {
            step(&mut c, &mut s, &mut link, now);
        }
        assert_eq!(c.channel_count(), 0);
    }

    /// An abort whose first CLOSEs are all lost (an outage) still reaches the
    /// peer: the closing side keeps retransmitting until the peer answers,
    /// so an idle far half is not left open.
    #[test]
    fn a_close_lost_in_an_outage_is_retransmitted_until_the_peer_answers() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let mut link = Link::clean();
        let id = c.open("target", 80).unwrap();
        step(&mut c, &mut s, &mut link, 0);
        c.abort(id);
        // The outage: six CLOSEs go nowhere.
        let mut lost = 0;
        let mut now = 1u64;
        while lost < 6 {
            lost += c.outgoing(now, RTO).len();
            now += RTO;
            assert!(now < 60_000, "the closing side stopped retransmitting after {lost}");
        }
        assert_eq!((c.channel_count(), s.channel_count()), (1, 1), "neither side gave up");
        // The link returns: the next CLOSE lands, the peer answers once, and
        // both sides retire.
        let mut closed = Vec::new();
        while s.channel_count() > 0 || c.channel_count() > 0 {
            let (_, se) = step(&mut c, &mut s, &mut link, now);
            closed.extend(se);
            now += RTO;
            assert!(now < 120_000, "the close never completed");
        }
        assert_eq!(closed, vec![FwdEvent::Closed { id, reason: None }]);
    }

    #[test]
    fn the_channel_bound_and_a_disabled_server_answer_fail() {
        let mut c = ForwardMux::new_client();
        for _ in 0..MAX_FORWARD_CHANNELS {
            assert!(c.open("t", 1).is_some());
        }
        assert!(c.open("t", 1).is_none(), "the client refuses locally at the bound");

        // A server at its bound answers the next OPEN with FAIL.
        let mut s = ForwardMux::new_server(true);
        let mut link = Link::clean();
        step(&mut c, &mut s, &mut link, 0);
        assert_eq!(s.channel_count(), MAX_FORWARD_CHANNELS);
        let over = ChannelId::new(false, KIND_FORWARD, 1_000);
        let open = ForwardPayload {
            flags: FWD_FLAG_OPEN,
            send_base: 0,
            recv_ack: 0,
            window: 1,
            open: Some(("t".into(), 1)),
            data: Vec::new(),
        }
        .encode();
        assert!(s.on_instruction(over, &open, 1, RTO).is_empty());
        let reply = s
            .outgoing(1, RTO)
            .into_iter()
            .find(|(id, _)| *id == over)
            .expect("the refused OPEN is answered");
        let p = ForwardPayload::decode(&reply.1).unwrap();
        assert_ne!(p.flags & FWD_FLAG_FAIL, 0);
        assert!(String::from_utf8_lossy(&p.data).contains("too many"));

        // POSH_TCP_FORWARD=0 on the remote host: every OPEN fails, by name.
        let mut off = ForwardMux::new_server(false);
        assert!(off.on_instruction(over, &open, 0, RTO).is_empty());
        let p = ForwardPayload::decode(&off.outgoing(0, RTO)[0].1).unwrap();
        assert_ne!(p.flags & FWD_FLAG_FAIL, 0);
        assert!(String::from_utf8_lossy(&p.data).contains("POSH_TCP_FORWARD=0"));
        assert_eq!(off.channel_count(), 0);
    }

    #[test]
    fn malformed_and_unknown_instructions_are_discarded_or_failed_never_adopted() {
        let mut s = ForwardMux::new_server(true);
        let id = ChannelId::new(false, KIND_FORWARD, 1);
        // A short header: silence.
        assert!(s.on_instruction(id, &[0u8; 5], 0, RTO).is_empty());
        assert!(s.outgoing(0, RTO).is_empty());
        // An unknown flag bit: ignored (§2).
        let mut odd = ForwardPayload {
            flags: FWD_FLAG_OPEN,
            send_base: 0,
            recv_ack: 0,
            window: 0,
            open: Some(("h".into(), 1)),
            data: Vec::new(),
        }
        .encode();
        odd[0] |= 0x80;
        assert!(s.on_instruction(id, &odd, 0, RTO).is_empty());
        assert_eq!(s.channel_count(), 0);
        // A bad open body: FAIL (§3).
        let mut bad = vec![FWD_FLAG_OPEN];
        bad.extend_from_slice(&[0u8; 20]);
        assert!(s.on_instruction(id, &bad, 0, RTO).is_empty());
        let p = ForwardPayload::decode(&s.outgoing(0, RTO)[0].1).unwrap();
        assert_ne!(p.flags & FWD_FLAG_FAIL, 0);
        // Data on an identifier nobody opened: answered CLOSE, never adopted.
        let stray = ChannelId::new(false, KIND_FORWARD, 9);
        let data = ForwardPayload {
            flags: 0,
            send_base: 0,
            recv_ack: 0,
            window: 0,
            open: None,
            data: b"x".to_vec(),
        }
        .encode();
        assert!(s.on_instruction(stray, &data, 0, RTO).is_empty());
        let p = ForwardPayload::decode(&s.outgoing(0, RTO)[0].1).unwrap();
        assert_ne!(p.flags & FWD_FLAG_CLOSE, 0);
        assert_eq!(s.channel_count(), 0);
    }

    #[test]
    fn a_timeout_cuts_the_in_flight_bound_and_progress_restores_it() {
        let (mut c, mut s) = (ForwardMux::new_client(), ForwardMux::new_server(true));
        let id = c.open("target", 80).unwrap();
        c.push(id, &pattern(FWD_BUF_MAX, 3));
        let first = c.outgoing(0, RTO);
        assert!(!first.is_empty());
        let start = c.stats().cwnd;
        // Nothing is acknowledged: the timer fires and halves the bound.
        let _ = c.outgoing(RTO, RTO);
        assert_eq!(c.stats().cwnd, start / 2);
        assert_eq!(c.stats().cuts, 1);
        // The backed-off interval doubles: nothing fires one RTO later.
        assert!(c.outgoing(2 * RTO, RTO).is_empty());
        // Deliver from here on; the bound grows back with progress.
        let mut link = Link::clean();
        let mut sink = Vec::new();
        for now in (3 * RTO..3 * RTO + 4_000).step_by(10) {
            step(&mut c, &mut s, &mut link, now);
            drain_rx(&mut s, id, &mut sink);
        }
        assert_eq!(sink.len(), FWD_BUF_MAX);
        assert!(c.stats().cwnd > start / 2, "additive recovery after the cut");
    }

    #[test]
    fn a_drain_is_capped_so_session_traffic_is_never_far_behind() {
        let mut c = ForwardMux::new_client();
        // Lift the in-flight bound out of the way to see the drain cap alone.
        c.cwnd = CWND_MAX;
        let ids: Vec<_> = (0..8).map(|_| c.open("t", 1).unwrap()).collect();
        for id in &ids {
            c.chans.iter_mut().find(|ch| ch.id == *id).unwrap().peer_window = FWD_BUF_MAX as u32;
            c.push(*id, &pattern(FWD_BUF_MAX, 0));
        }
        let batch = c.outgoing(0, RTO);
        let data: usize = batch
            .iter()
            .map(|(_, w)| ForwardPayload::decode(w).unwrap().data.len())
            .sum();
        assert!(data <= DRAIN_MAX, "one drain emitted {data} bytes");
        assert_eq!(c.next_deadline(RTO), Some(0), "and asks to be drained again at once");
    }

    // -- the sockets --------------------------------------------------------

    #[test]
    fn bind_all_is_all_or_nothing_and_names_the_taken_port() {
        let taken = TcpListener::bind("127.0.0.1:0").unwrap();
        let taken_port = taken.local_addr().unwrap().port();
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = probe.local_addr().unwrap().port();
        drop(probe);
        let specs = vec![spec("127.0.0.1", free_port, "h", 1), spec("127.0.0.1", taken_port, "h", 2)];
        let err = bind_all(&specs, 1).err().expect("the taken port fails the set");
        assert!(
            err.starts_with(&format!("cannot listen on 127.0.0.1:{taken_port}: ")),
            "{err}"
        );
        // The first listener was dropped with the failure: its port is free.
        TcpListener::bind(("127.0.0.1", free_port)).expect("no listener was kept");
    }

    #[test]
    fn the_default_bind_address_is_loopback_only() {
        let s = ForwardSpec::parse("5173:127.0.0.1:5173").unwrap();
        let ip: IpAddr = s.bind_host.parse().unwrap();
        assert!(ip.is_loopback());
    }

    #[test]
    fn connect_target_reports_a_refused_port_by_name() {
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let err = connect_target("127.0.0.1", port).unwrap_err();
        assert!(
            err.starts_with(&format!("could not connect to 127.0.0.1:{port}: ")),
            "{err}"
        );
    }
}
